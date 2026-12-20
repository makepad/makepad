//! Safe host-side event-payload ring, clipboard store, and keyboard layout state for `wm_bridge`.
//!
//! Strictly `#![forbid(unsafe_code)]`: raw pointer FFI marshaling lives in thin 3-line hooks in
//! `wm_bridge.rs`, which delegate here using safe Rust slices.
#![forbid(unsafe_code)]

use makepad_os_core::keymap::KeyboardLayout;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Mutex;

/// Maximum pending event payloads kept per surface (matches `EVENT_QUEUE = 64`).
pub const MAX_SURFACE_PAYLOAD_SLOTS: usize = 64;
/// Maximum byte size for UTF-8 text or IME preedit/commit payloads (4 KiB).
pub const MAX_TEXT_EVENT_BYTES: usize = 4 * 1024;
/// Maximum byte size for packed clipboard transfers (16 MiB + 4 KiB framing slack).
pub const MAX_CLIPBOARD_TRANSFER_BYTES: usize = 16 * 1024 * 1024 + 4096;

const EPERM: i32 = 1;
const ENOENT: i32 = 2;
const EINVAL: i32 = 22;
const ENOSPC: i32 = 28;

#[derive(Default)]
struct SurfaceRing {
    slots: VecDeque<(u32, Vec<u8>)>,
}

impl SurfaceRing {
    fn push(&mut self, id: u32, payload: Vec<u8>) {
        if self.slots.len() >= MAX_SURFACE_PAYLOAD_SLOTS {
            self.slots.pop_front();
        }
        self.slots.push_back((id, payload));
    }

    fn take(&mut self, id: u32, dst: &mut [u8]) -> i64 {
        let Some(pos) = self.slots.iter().position(|(slot_id, _)| *slot_id == id) else {
            return -i64::from(ENOENT);
        };
        let len = self.slots[pos].1.len();
        if dst.is_empty() {
            return len as i64;
        }
        if dst.len() < len {
            return -i64::from(ENOSPC);
        }
        if let Some((_, bytes)) = self.slots.remove(pos) {
            dst[..len].copy_from_slice(&bytes);
            len as i64
        } else {
            -i64::from(ENOENT)
        }
    }
}

struct BridgeState {
    next_payload_id: u32,
    rings: HashMap<u32, SurfaceRing>,
    clipboard_slots: [Vec<u8>; 2],
    clipboard_gen: [u64; 2],
    focused_surface_id: Option<u32>,
}

impl BridgeState {
    fn new() -> Self {
        Self {
            next_payload_id: 1,
            rings: HashMap::new(),
            clipboard_slots: [Vec::new(), Vec::new()],
            clipboard_gen: [0, 0],
            focused_surface_id: None,
        }
    }
}

static STATE: Mutex<Option<BridgeState>> = Mutex::new(None);
static ACTIVE_LAYOUT: AtomicU8 = AtomicU8::new(KeyboardLayout::UsQwerty as u8);

fn with_state<R>(f: impl FnOnce(&mut BridgeState) -> R) -> R {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = guard.get_or_insert_with(BridgeState::new);
    f(st)
}

/// Queue an event payload (`WM_EV_TEXT_UTF8`, `WM_EV_IME_*`, or `WM_EV_CLIPBOARD_READY`)
/// into `surface_id`'s bounded 64-slot ring and return its non-zero `payload_id`.
#[allow(dead_code)]
pub fn push_event_bytes(surface_id: u32, payload: Vec<u8>, is_clipboard: bool) -> Result<u32, i32> {
    if surface_id == 0 {
        return Err(-EINVAL);
    }
    let limit = if is_clipboard {
        MAX_CLIPBOARD_TRANSFER_BYTES
    } else {
        MAX_TEXT_EVENT_BYTES
    };
    if payload.len() > limit {
        return Err(-ENOSPC);
    }
    Ok(with_state(|st| {
        let id = st.next_payload_id;
        st.next_payload_id = st.next_payload_id.wrapping_add(1).max(1);
        st.rings.entry(surface_id).or_default().push(id, payload);
        id
    }))
}

/// Consume `payload_id` for `surface_id` into `dst`.
///
/// Passing an empty `dst` queries the byte length without consuming the payload.
/// Returns bytes copied (`>= 0`), `-ENOENT` if absent, or `-ENOSPC` if `dst` is too small.
pub fn take_event_bytes(surface_id: u32, payload_id: u32, dst: &mut [u8]) -> i64 {
    if surface_id == 0 || payload_id == 0 {
        return -i64::from(EINVAL);
    }
    with_state(|st| match st.rings.get_mut(&surface_id) {
        Some(ring) => ring.take(payload_id, dst),
        None => -i64::from(ENOENT),
    })
}

/// Drop all queued event payloads owned by a destroyed surface.
pub fn clear_surface(surface_id: u32) {
    with_state(|st| {
        st.rings.remove(&surface_id);
        if st.focused_surface_id == Some(surface_id) {
            st.focused_surface_id = None;
        }
    });
}

/// Update which surface currently holds WM keyboard focus (gates `clipboard_read`).
pub fn set_focused_surface(surface_id: Option<u32>) {
    with_state(|st| {
        st.focused_surface_id = surface_id;
    });
}

/// Query which surface currently holds WM keyboard focus.
pub fn focused_surface() -> Option<u32> {
    with_state(|st| st.focused_surface_id)
}

/// Store packed clipboard payload bytes in `slot` (`0` = Clipboard, `1` = PrimarySelection).
pub fn clipboard_set(slot: u32, data: &[u8]) -> i32 {
    let idx = slot as usize;
    if idx >= 2 {
        return -EINVAL;
    }
    if data.len() > MAX_CLIPBOARD_TRANSFER_BYTES {
        return -ENOSPC;
    }
    with_state(|st| {
        st.clipboard_slots[idx].clear();
        st.clipboard_slots[idx].extend_from_slice(data);
        st.clipboard_gen[idx] = st.clipboard_gen[idx].wrapping_add(1).max(1);
    });
    0
}

/// Focus-gated read of packed clipboard bytes from `slot` for `surface_id`.
///
/// Passing an empty `dst` queries the current byte length. Returns `-EPERM` when a non-zero
/// `surface_id` is not focused and `allow_unfocused` is false.
pub fn clipboard_read(slot: u32, surface_id: u32, allow_unfocused: bool, dst: &mut [u8]) -> i64 {
    let idx = slot as usize;
    if idx >= 2 {
        return -i64::from(EINVAL);
    }
    with_state(|st| {
        if !allow_unfocused && (surface_id == 0 || st.focused_surface_id != Some(surface_id)) {
            return -i64::from(EPERM);
        }
        let data = &st.clipboard_slots[idx];
        if dst.is_empty() {
            return data.len() as i64;
        }
        if dst.len() < data.len() {
            return -i64::from(ENOSPC);
        }
        dst[..data.len()].copy_from_slice(data);
        data.len() as i64
    })
}

/// Switch the active international keyboard layout (`0`=US, `1`=UK, `2`=DE, `3`=FR, `4`=NL-Intl).
pub fn set_keyboard_layout(layout_id: u32) -> i32 {
    let Ok(byte) = u8::try_from(layout_id) else {
        return -EINVAL;
    };
    let Some(layout) = KeyboardLayout::from_u8(byte) else {
        return -EINVAL;
    };
    ACTIVE_LAYOUT.store(layout as u8, Ordering::Release);
    0
}

/// Read the active international keyboard layout.
#[allow(dead_code)]
pub fn keyboard_layout() -> KeyboardLayout {
    KeyboardLayout::from_u8(ACTIVE_LAYOUT.load(Ordering::Acquire))
        .unwrap_or(KeyboardLayout::UsQwerty)
}
