//! MakepadOS WM input/IME/clipboard event translator into `makepad-hal` events.
//!
//! Translates `WmInputEvent` wire records (`WM_EV_KEY`, `WM_EV_TEXT_UTF8`, `WM_EV_IME_PREEDIT`,
//! `WM_EV_IME_COMMIT`, `WM_EV_IME_CANCEL`, `WM_EV_CLIPBOARD_READY`, `WM_EV_FOCUS`) into
//! `makepad_hal::buffers::EventQueue` entries (`HalEvent::{KeyDown, KeyUp, Text, Ime, Clipboard, Focus}`).
#![forbid(unsafe_code)]

use makepad_hal::{buffers::EventQueue, input, Id};

/// `WmInputEvent::kind` constants mirroring `os/makepad_os/wm/src/surface.rs`.
pub const WM_EV_KEY: u32 = 3;
pub const WM_EV_FOCUS: u32 = 5;
pub const WM_EV_TEXT_UTF8: u32 = 8;
pub const WM_EV_IME_PREEDIT: u32 = 9;
pub const WM_EV_IME_COMMIT: u32 = 10;
pub const WM_EV_IME_CANCEL: u32 = 11;
pub const WM_EV_CLIPBOARD_READY: u32 = 12;

/// `WmInputEvent::mods` bits mirroring `os/makepad_os/wm/src/surface.rs::mods`.
pub const WM_MOD_SHIFT: u32 = 1;
pub const WM_MOD_CONTROL: u32 = 2;
pub const WM_MOD_ALT: u32 = 4;
pub const WM_MOD_LOGO: u32 = 8;
pub const WM_MOD_ALTGR: u32 = 16;
pub const WM_MOD_CAPS_LOCK: u32 = 32;
pub const WM_MOD_NUM_LOCK: u32 = 64;
pub const WM_MOD_REPEAT: u32 = 128;

/// 24-byte `#[repr(C)]` event matching `os/makepad_os/wm/src/surface.rs::WmInputEvent`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WmRawEvent {
    pub kind: u32,
    pub a: i32,
    pub b: i32,
    pub mods: u32,
    pub timestamp_ns: u64,
}

const _: () = assert!(core::mem::size_of::<WmRawEvent>() == 24);

/// Map `WmInputEvent::mods` into `makepad_hal::input::MOD_*` bits.
pub const fn wm_mods_to_hal_mods(wm_mods: u32) -> u32 {
    let mut out = 0u32;
    if wm_mods & WM_MOD_SHIFT != 0 {
        out |= input::MOD_SHIFT;
    }
    if wm_mods & WM_MOD_CONTROL != 0 {
        out |= input::MOD_CONTROL;
    }
    if wm_mods & WM_MOD_ALT != 0 {
        out |= input::MOD_ALT;
    }
    if wm_mods & WM_MOD_LOGO != 0 {
        out |= input::MOD_LOGO;
    }
    out
}

/// Unpack IME highlight `(start, end)` byte range from `WM_EV_IME_PREEDIT`'s `b` field.
pub const fn unpack_ime_highlight(b: i32) -> (u32, u32) {
    let bits = b as u32;
    ((bits >> 16) & 0xFFFF, bits & 0xFFFF)
}

/// Translate one MakepadOS WM event into the HAL `EventQueue`.
///
/// `fetch_payload` retrieves the variable-length byte buffer for `payload_id` (backed on-device
/// by `mkp_wm_take_event_bytes`). Returns `true` if an event was emitted into `queue`.
pub fn translate_wm_event(
    window: Id,
    ev: &WmRawEvent,
    fetch_payload: &mut dyn FnMut(u32) -> Option<Vec<u8>>,
    queue: &mut EventQueue,
) -> bool {
    match ev.kind {
        WM_EV_KEY => {
            let hal_mods = wm_mods_to_hal_mods(ev.mods);
            let key = ev.a as u32;
            if ev.b != 0 {
                let repeat = (ev.mods & WM_MOD_REPEAT) != 0;
                queue.key_down(window, key, repeat, hal_mods);
            } else {
                queue.key_up(window, key, hal_mods);
            }
            true
        }
        WM_EV_FOCUS => {
            queue.focus(window, ev.a != 0);
            true
        }
        WM_EV_TEXT_UTF8 => {
            let payload_id = ev.a as u32;
            let Some(mut bytes) = fetch_payload(payload_id) else {
                return false;
            };
            let max_len = ev.b.max(0) as usize;
            if max_len > 0 && bytes.len() > max_len {
                bytes.truncate(max_len);
            }
            queue.text(window, input::text::TYPED, &bytes, 0);
            true
        }
        WM_EV_IME_PREEDIT => {
            let payload_id = ev.a as u32;
            let Some(bytes) = fetch_payload(payload_id) else {
                return false;
            };
            let (start, end) = unpack_ime_highlight(ev.b);
            queue.ime(window, input::ime::UPDATE, start, end, &bytes);
            true
        }
        WM_EV_IME_COMMIT => {
            let payload_id = ev.a as u32;
            let Some(mut bytes) = fetch_payload(payload_id) else {
                return false;
            };
            let max_len = ev.b.max(0) as usize;
            if max_len > 0 && bytes.len() > max_len {
                bytes.truncate(max_len);
            }
            queue.ime(window, input::ime::COMMIT, 0, bytes.len() as u32, &bytes);
            true
        }
        WM_EV_IME_CANCEL => {
            queue.ime(window, input::ime::CANCEL, 0, 0, &[]);
            true
        }
        WM_EV_CLIPBOARD_READY => {
            let req = u64::from(ev.a as u32);
            let payload_id = ev.b as u32;
            if let Some(bytes) = fetch_payload(payload_id) {
                queue.clipboard(req, true, &bytes);
                true
            } else {
                queue.clipboard(req, false, &[]);
                true
            }
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_hal::{clipboard::ClipboardData, HalEvent};

    #[test]
    fn makepados_wm_events_translate_to_hal_events() {
        let mut q = EventQueue::new();
        let win = Id::new(1, 1);

        // KeyDown with repeat + Shift
        assert!(translate_wm_event(
            win,
            &WmRawEvent {
                kind: WM_EV_KEY,
                a: 30,
                b: 1,
                mods: WM_MOD_SHIFT | WM_MOD_REPEAT,
                timestamp_ns: 1,
            },
            &mut |_| None,
            &mut q,
        ));
        // KeyUp
        assert!(translate_wm_event(
            win,
            &WmRawEvent { kind: WM_EV_KEY, a: 30, b: 0, mods: 0, timestamp_ns: 2 },
            &mut |_| None,
            &mut q,
        ));
        // Text UTF-8
        assert!(translate_wm_event(
            win,
            &WmRawEvent { kind: WM_EV_TEXT_UTF8, a: 10, b: 2, mods: 0, timestamp_ns: 3 },
            &mut |id| (id == 10).then(|| "é".as_bytes().to_vec()),
            &mut q,
        ));
        // IME Preedit with highlight (0, 3)
        assert!(translate_wm_event(
            win,
            &WmRawEvent { kind: WM_EV_IME_PREEDIT, a: 11, b: 3, mods: 0, timestamp_ns: 4 },
            &mut |id| (id == 11).then(|| "é".as_bytes().to_vec()),
            &mut q,
        ));
        // IME Commit
        assert!(translate_wm_event(
            win,
            &WmRawEvent { kind: WM_EV_IME_COMMIT, a: 12, b: 2, mods: 0, timestamp_ns: 5 },
            &mut |id| (id == 12).then(|| "é".as_bytes().to_vec()),
            &mut q,
        ));
        // IME Cancel
        assert!(translate_wm_event(
            win,
            &WmRawEvent { kind: WM_EV_IME_CANCEL, a: 0, b: 0, mods: 0, timestamp_ns: 6 },
            &mut |_| None,
            &mut q,
        ));
        // Clipboard Ready
        let packed = ClipboardData { text: "paste".into(), ..Default::default() }.pack();
        assert!(translate_wm_event(
            win,
            &WmRawEvent { kind: WM_EV_CLIPBOARD_READY, a: 42, b: 13, mods: 0, timestamp_ns: 7 },
            &mut |id| (id == 13).then(|| packed.clone()),
            &mut q,
        ));

        let mut store = makepad_hal::EventStore::new(0, 16, 4096);
        let mut buf = store.buf();
        let n = q.drain_into(&mut buf);
        assert_eq!(n, 7);
        let decoded: Vec<HalEvent<'_>> = store.reader(n, buf.arena_len).map(|(_, ev)| ev).collect();
        assert_eq!(
            decoded[0],
            HalEvent::KeyDown { window: win, key: 30, repeat: true, mods: input::MOD_SHIFT }
        );
        assert_eq!(decoded[1], HalEvent::KeyUp { window: win, key: 30, mods: 0 });
        assert_eq!(
            decoded[2],
            HalEvent::Text { window: win, kind: input::text::TYPED, text: "é".as_bytes(), flags: 0 }
        );
        assert_eq!(
            decoded[3],
            HalEvent::Ime { window: win, kind: input::ime::UPDATE, start: 0, end: 3, text: "é".as_bytes() }
        );
        assert_eq!(
            decoded[4],
            HalEvent::Ime { window: win, kind: input::ime::COMMIT, start: 0, end: 2, text: "é".as_bytes() }
        );
        assert_eq!(
            decoded[5],
            HalEvent::Ime { window: win, kind: input::ime::CANCEL, start: 0, end: 0, text: &[] }
        );
        assert_eq!(
            decoded[6],
            HalEvent::Clipboard { req: 42, supported: true, content: packed.as_slice() }
        );
    }
}
