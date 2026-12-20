//! Apple Magic Keyboard and Magic Trackpad 2/3 wire formats, shared by the wired USB HID driver
//! and the Bluetooth HID profile so both transports behave the same.
//!
//! - [`identify_apple_magic`]: the vendor/product table (USB vendor 0x05AC, Bluetooth 0x004C).
//! - [`parse_trackpad_report`] / [`for_each_trackpad_frame`]: the multitouch input reports
//!   (USB 0x44, Bluetooth 0x31, Bluetooth coalesced 0xF7) as [`MagicTouchFrame`]s of 9-byte
//!   [`MagicContact`]s. The gestures on top live in `touchpad_gesture`.
//! - [`AppleMagicKeyboard`]: report 0x01 (keys, with the Fn layer), 0x02 (media bitmask),
//!   0x11 (legacy Bluetooth special keys) and 0x47 (battery) as evdev key events.
//!
//! No allocation, no floating point, no `unsafe`; every report is bounds-checked. Cost per
//! report: at most 16 contacts decoded, or two passes over 6 key slots.
#![forbid(unsafe_code)]

use makepad_os_core::usb::hid_usage_to_key;
use makepad_os_core::virtio::{VirtioInputEvent, EV_KEY, EV_SYN};

pub const APPLE_USB_VID: u16 = 0x05AC;
pub const APPLE_BT_VID: u16 = 0x004C;

/// Known Apple Magic input product IDs (USB-C, Lightning, Bluetooth).
pub const PID_MAGIC_TRACKPAD_2: u16 = 0x0265; // A1535 (Lightning + BT)
pub const PID_MAGIC_TRACKPAD_USBC: u16 = 0x0324; // A3120 (USB-C + BT)
pub const PID_MAGIC_KBD_2: u16 = 0x0267; // A1644 (Lightning + BT)
pub const PID_MAGIC_KBD_2_NUM: u16 = 0x026C; // A1843 (Numeric, Lightning + BT)
pub const PID_MAGIC_KBD_3_TID: u16 = 0x029A; // A2449 (Touch ID, Lightning + BT)
pub const PID_MAGIC_KBD_3: u16 = 0x029C; // A2450 (Lightning + BT)
pub const PID_MAGIC_KBD_3_TID_NUM: u16 = 0x029F; // A2520 (Touch ID + Numeric, Lightning + BT)
pub const PID_MAGIC_KBD_USBC: u16 = 0x0320; // A3203 (USB-C + BT)
pub const PID_MAGIC_KBD_USBC_TID: u16 = 0x0321; // A3118 (Touch ID, USB-C + BT)
pub const PID_MAGIC_KBD_USBC_TID_NUM: u16 = 0x0322; // A3119 (Touch ID + Numeric, USB-C + BT)

pub const MAGIC_MAX_CONTACTS: usize = 16;
pub const MAGIC_CONTACT_LEN: usize = 9;
pub const MAGIC_TP2_USB_REPORT_ID: u8 = 0x44;
/// The report ID other hosts' drivers document for the wired Trackpad 2 multitouch report;
/// accepted with the same 12-byte header so either firmware's numbering decodes.
pub const MAGIC_TP2_USB_REPORT_ID_ALT: u8 = 0x02;
pub const MAGIC_TP2_BT_REPORT_ID: u8 = 0x31;
pub const MAGIC_TP2_BT_DOUBLE_REPORT_ID: u8 = 0xF7;
pub const MAGIC_BATTERY_REPORT_ID: u8 = 0x47;
pub const MAGIC_KBD_REPORT_ID: u8 = 0x01;
pub const MAGIC_KBD_MEDIA_REPORT_ID: u8 = 0x02;
pub const MAGIC_KBD_LEGACY_BT_REPORT_ID: u8 = 0x11;
/// Wired multitouch enable: HID SET_REPORT, Feature, report 0x02, this payload.
pub const MAGIC_TP2_USB_MT_ENABLE: [u8; 2] = [0x02, 0x01];
/// Bluetooth multitouch enable on the HIDP control channel: SET_REPORT|Feature, report 0xF1.
pub const MAGIC_TP2_BT_MT_ENABLE: [u8; 4] = [0x53, 0xF1, 0x02, 0x01];
/// HIDP transaction header in front of Bluetooth input reports (DATA | Input).
pub const HIDP_DATA_INPUT: u8 = 0xA1;

pub const KEY_FN: u16 = 0x1D0;
pub const KEY_EJECTCD: u16 = 161;
pub const KEY_SLEEP: u16 = 142;
pub const KEY_BRIGHTNESSDOWN: u16 = 224;
pub const KEY_BRIGHTNESSUP: u16 = 225;
pub const KEY_PREVIOUSSONG: u16 = 165;
pub const KEY_PLAYPAUSE: u16 = 164;
pub const KEY_NEXTSONG: u16 = 163;
pub const KEY_MUTE: u16 = 113;
pub const KEY_VOLUMEDOWN: u16 = 114;
pub const KEY_VOLUMEUP: u16 = 115;
pub const KEY_SCALE: u16 = 120;
pub const KEY_SEARCH: u16 = 217;
pub const KEY_DICTATE: u16 = 582;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppleMagicKind {
    /// 9-byte contacts, Force Touch click, MT enable 0x02 (USB) / 0xF1 (BT).
    Trackpad2,
    /// A1644 / A1843: Fn is bit 0 of report 0x01's ninth payload byte.
    KeyboardGen2,
    /// A2449 / A2450 / A2520 / A3118 / A3119 / A3203: Fn is bit 1, and report 0x02 media.
    KeyboardAppleSilicon,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppleMagicModel {
    pub product_id: u16,
    pub kind: AppleMagicKind,
    pub name: &'static str,
}

impl AppleMagicModel {
    pub const fn is_trackpad(&self) -> bool {
        matches!(self.kind, AppleMagicKind::Trackpad2)
    }
}

const fn model(product_id: u16, kind: AppleMagicKind, name: &'static str) -> Option<AppleMagicModel> {
    Some(AppleMagicModel { product_id, kind, name })
}

/// The Magic device behind a USB (0x05AC) or Bluetooth Device ID (0x004C) vendor and product.
pub const fn identify_apple_magic(vendor: u16, product: u16) -> Option<AppleMagicModel> {
    use AppleMagicKind::*;
    if vendor != APPLE_USB_VID && vendor != APPLE_BT_VID {
        return None;
    }
    match product {
        PID_MAGIC_TRACKPAD_2 => model(product, Trackpad2, "Magic Trackpad 2"),
        PID_MAGIC_TRACKPAD_USBC => model(product, Trackpad2, "Magic Trackpad (USB-C)"),
        PID_MAGIC_KBD_2 => model(product, KeyboardGen2, "Magic Keyboard"),
        PID_MAGIC_KBD_2_NUM => model(product, KeyboardGen2, "Magic Keyboard with Numeric Keypad"),
        PID_MAGIC_KBD_3_TID => model(product, KeyboardAppleSilicon, "Magic Keyboard with Touch ID"),
        PID_MAGIC_KBD_3 => model(product, KeyboardAppleSilicon, "Magic Keyboard"),
        PID_MAGIC_KBD_3_TID_NUM => {
            model(product, KeyboardAppleSilicon, "Magic Keyboard with Touch ID and Numeric Keypad")
        }
        PID_MAGIC_KBD_USBC => model(product, KeyboardAppleSilicon, "Magic Keyboard (USB-C)"),
        PID_MAGIC_KBD_USBC_TID => model(product, KeyboardAppleSilicon, "Magic Keyboard with Touch ID (USB-C)"),
        PID_MAGIC_KBD_USBC_TID_NUM => {
            model(product, KeyboardAppleSilicon, "Magic Keyboard with Touch ID and Numeric Keypad (USB-C)")
        }
        _ => None,
    }
}

/// A wired Magic device, which needs the full HID driver even beside boot-protocol interfaces.
pub const fn is_apple_magic_usb(vendor: u16, product: u16) -> bool {
    vendor == APPLE_USB_VID && identify_apple_magic(vendor, product).is_some()
}

// --- trackpad ------------------------------------------------------------------------------------

/// Magic Trackpad contact widths are raw ellipse axes on a 0..=255 scale.
/// A continuous single-finger stroke can reach 174. Reserve the broad end
/// of the range for palms on both the USB and Bluetooth report paths.
pub const MAGIC_TRACKPAD_CONFIG: makepad_os_core::touchpad_gesture::TouchpadConfig =
    makepad_os_core::touchpad_gesture::TouchpadConfig {
        palm_major_threshold: 224,
        ..makepad_os_core::touchpad_gesture::TouchpadConfig::DEFAULT
    };

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TouchState {
    #[default]
    None,
    Hover,
    Touching,
    Lifting,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MagicContact {
    /// 4-bit hardware tracking ID (`0..=15`).
    pub id: u8,
    /// Signed 13-bit X coordinate (`-4096..=4095`; right is `+X`).
    pub x: i16,
    /// Signed 13-bit Y coordinate (down is `+Y`, negated from the sensor's up-Y).
    pub y: i16,
    /// Ellipse major/minor axes (`0..=255`).
    pub touch_major: u8,
    pub touch_minor: u8,
    /// 6-bit contact area (`0..=63`).
    pub size: u8,
    /// Contact pressure (`0..=255`).
    pub pressure: u8,
    /// 3-bit signed orientation (`-4..=3`).
    pub orientation: i8,
    /// Raw upper nibble of byte 3 (`f[3] >> 4`), kept for hardware bring-up diagnostics.
    pub raw_state: u8,
    pub state: TouchState,
}

/// The low 13 bits of `raw` as a signed value.
const fn sign13(raw: u16) -> i16 {
    ((raw << 3) as i16) >> 3
}

impl MagicContact {
    pub const EMPTY: Self = Self {
        id: 0,
        x: 0,
        y: 0,
        touch_major: 0,
        touch_minor: 0,
        size: 0,
        pressure: 0,
        orientation: 0,
        raw_state: 0,
        state: TouchState::None,
    };

    pub fn decode(f: &[u8; MAGIC_CONTACT_LEN]) -> Self {
        let raw_x = u16::from(f[0]) | (u16::from(f[1] & 0x1F) << 8);
        let raw_y = (u16::from(f[1]) >> 5) | (u16::from(f[2]) << 3) | (u16::from(f[3] & 0x03) << 11);
        let raw_state = f[3] >> 4;
        let state = match f[3] & 0xC0 {
            0x80 | 0xC0 => TouchState::Touching,
            0x40 => TouchState::Lifting,
            _ => match raw_state {
                0 => TouchState::None,
                1 | 2 => TouchState::Hover,
                _ => TouchState::Lifting,
            },
        };
        Self {
            id: f[8] & 0x0F,
            x: sign13(raw_x),
            y: sign13(raw_y).saturating_neg(),
            touch_major: f[4],
            touch_minor: f[5],
            size: f[6] & 0x3F,
            pressure: f[7],
            orientation: (f[8] >> 5) as i8 - 4,
            raw_state,
            state,
        }
    }

    /// On the surface: touching, with some pressure or contact area.
    pub const fn is_active(&self) -> bool {
        matches!(self.state, TouchState::Touching) && (self.pressure > 0 || self.touch_major > 0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MagicTouchFrame {
    pub clicked: bool,
    pub timestamp_ticks: u32,
    pub count: u8,
    pub contacts: [MagicContact; MAGIC_MAX_CONTACTS],
}

impl MagicTouchFrame {
    pub const EMPTY: Self =
        Self { clicked: false, timestamp_ticks: 0, count: 0, contacts: [MagicContact::EMPTY; MAGIC_MAX_CONTACTS] };

    pub fn contacts(&self) -> &[MagicContact] {
        &self.contacts[..usize::from(self.count).min(MAGIC_MAX_CONTACTS)]
    }
}

impl From<&MagicTouchFrame> for makepad_os_core::touchpad_gesture::TouchFrame {
    fn from(src: &MagicTouchFrame) -> Self {
        let mut out = Self {
            clicked: src.clicked,
            timestamp_ticks: src.timestamp_ticks,
            count: src.count.min(makepad_os_core::touchpad_gesture::MAX_TOUCH_CONTACTS as u8),
            contacts: [makepad_os_core::touchpad_gesture::TouchContact::EMPTY; makepad_os_core::touchpad_gesture::MAX_TOUCH_CONTACTS],
        };
        for (dst, c) in out.contacts.iter_mut().zip(src.contacts()) {
            *dst = makepad_os_core::touchpad_gesture::TouchContact {
                id: c.id,
                x: c.x,
                y: c.y,
                touch_major: c.touch_major,
                active: c.is_active(),
            };
        }
        out
    }
}

/// The 18-bit timestamp packed from bit 6 of `b[0]` on.
fn ticks18(b: &[u8]) -> u32 {
    (u32::from(b[0]) >> 6) | (u32::from(b[1]) << 2) | (u32::from(b[2]) << 10)
}

/// Decodes a USB (`0x44`) or Bluetooth (`0x31`) multitouch report (report ID first, HIDP
/// prefix already stripped) into a frame. `None` if short, of another report ID, or if the
/// contact tail is not a multiple of 9 bytes. Contacts beyond 16 are dropped.
pub fn parse_trackpad_report(report: &[u8]) -> Option<MagicTouchFrame> {
    let header = match *report.first()? {
        MAGIC_TP2_USB_REPORT_ID | MAGIC_TP2_USB_REPORT_ID_ALT => 12,
        MAGIC_TP2_BT_REPORT_ID => 4,
        _ => return None,
    };
    let (contacts, rest) = report.get(header..)?.as_chunks::<MAGIC_CONTACT_LEN>();
    if !rest.is_empty() {
        return None;
    }
    let mut frame = MagicTouchFrame {
        clicked: report[1] & 0x01 != 0,
        timestamp_ticks: if header == 12 { ticks18(&report[9..12]) } else { ticks18(&report[1..4]) },
        ..MagicTouchFrame::default()
    };
    for (slot, f) in frame.contacts.iter_mut().zip(contacts) {
        *slot = MagicContact::decode(f);
        frame.count += 1;
    }
    Some(frame)
}

/// Every frame in one trackpad report: one for `0x44`/`0x31`, up to two for the coalesced
/// `0xF7` (`[0xF7, len1, first[len1], second..]`, one level deep: a nested `0xF7` is refused).
/// Returns how many frames were decoded.
pub fn for_each_trackpad_frame(report: &[u8], each: &mut impl FnMut(&MagicTouchFrame)) -> usize {
    let mut one = |r: &[u8]| match parse_trackpad_report(r) {
        Some(frame) => {
            each(&frame);
            1
        }
        None => 0,
    };
    match report {
        [MAGIC_TP2_BT_DOUBLE_REPORT_ID, len1, rest @ ..] => {
            let Some((first, second)) = rest.split_at_checked(usize::from(*len1)) else { return 0 };
            one(first) + one(second)
        }
        _ => one(report),
    }
}

// --- keyboard ------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FnMode {
    /// macOS default: F1-F12 send media/brightness; Fn + F1-F12 send F1-F12.
    #[default]
    MediaDefault,
    /// Developer mode: F1-F12 send F1-F12; Fn + F1-F12 send media/brightness.
    FKeysDefault,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MagicBattery {
    /// 0..=100
    pub percent: u8,
    pub charging: bool,
    pub valid: bool,
}

/// The Apple layer printed on F1..F12.
const F_ROW_MEDIA: [u16; 12] = [
    KEY_BRIGHTNESSDOWN,
    KEY_BRIGHTNESSUP,
    KEY_SCALE,
    KEY_SEARCH,
    KEY_DICTATE,
    KEY_SLEEP,
    KEY_PREVIOUSSONG,
    KEY_PLAYPAUSE,
    KEY_NEXTSONG,
    KEY_MUTE,
    KEY_VOLUMEDOWN,
    KEY_VOLUMEUP,
];

/// Report 0x02's bits 0..=9.
const MEDIA_BITS: [u16; 10] = [
    KEY_BRIGHTNESSDOWN,
    KEY_BRIGHTNESSUP,
    KEY_PREVIOUSSONG,
    KEY_PLAYPAUSE,
    KEY_NEXTSONG,
    KEY_MUTE,
    KEY_VOLUMEDOWN,
    KEY_VOLUMEUP,
    KEY_EJECTCD,
    KEY_FN,
];
const MEDIA_FN: u16 = 1 << 9;
const MEDIA_EJECT: u16 = 1 << 8;

/// The modifier byte's bits 0..=7 as evdev keys (left Ctrl, Shift, Alt, Meta, then right).
const MODIFIER_KEYS: [u16; 8] = [29, 42, 56, 125, 97, 54, 100, 126];

/// A Magic Keyboard's held state. Keys are tracked as evdev codes after the Fn layer, so a
/// press and its release always name the same key even when Fn changes in between.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppleMagicKeyboard {
    kind: AppleMagicKind,
    fn_mode: FnMode,
    mods: u8,
    keys: [u16; 6],
    /// Report 0x01's ninth payload byte (bits 0 and 1).
    special: u8,
    media_mask: u16,
    /// Report 0x11's bits 3 (eject) and 4 (Fn).
    legacy: u8,
    battery: MagicBattery,
}

impl AppleMagicKeyboard {
    pub const fn new(kind: AppleMagicKind, fn_mode: FnMode) -> Self {
        Self { kind, fn_mode, mods: 0, keys: [0; 6], special: 0, media_mask: 0, legacy: 0, battery: BATTERY_NONE }
    }

    pub const fn kind(&self) -> AppleMagicKind {
        self.kind
    }
    pub const fn fn_mode(&self) -> FnMode {
        self.fn_mode
    }
    pub fn set_fn_mode(&mut self, mode: FnMode) {
        self.fn_mode = mode;
    }
    pub const fn battery(&self) -> MagicBattery {
        self.battery
    }

    /// (Fn, Eject, Lock) as currently held, over every report that carries them.
    fn specials(&self) -> [bool; 3] {
        let (fn_bit, other) = match self.kind {
            AppleMagicKind::KeyboardGen2 => (0x01, 0x02),
            _ => (0x02, 0x01),
        };
        let gen2 = matches!(self.kind, AppleMagicKind::KeyboardGen2);
        [
            self.special & fn_bit != 0 || self.media_mask & MEDIA_FN != 0 || self.legacy & 0x10 != 0,
            (gen2 && self.special & other != 0) || self.media_mask & MEDIA_EJECT != 0 || self.legacy & 0x08 != 0,
            !gen2 && self.special & other != 0,
        ]
    }

    fn fn_down(&self) -> bool {
        self.specials()[0]
    }

    /// Usage -> evdev key through the Fn layer.
    fn remap(&self, usage: u8, fn_down: bool) -> u16 {
        let usage = if fn_down {
            match usage {
                0x2A => 0x4C, // Backspace -> Delete
                0x50 => 0x4A, // Left -> Home
                0x4F => 0x4D, // Right -> End
                0x52 => 0x4B, // Up -> Page Up
                0x51 => 0x4E, // Down -> Page Down
                0x28 => 0x58, // Return -> keypad Enter
                u => u,
            }
        } else {
            usage
        };
        if (0x3A..=0x45).contains(&usage) && (matches!(self.fn_mode, FnMode::MediaDefault) != fn_down) {
            return F_ROW_MEDIA[usize::from(usage - 0x3A)];
        }
        hid_usage_to_key(usage)
    }

    /// One input report, report ID first (a leading HIDP `0xA1` is stripped). `false` when it
    /// is not a Magic Keyboard report or is too short (ignored). Ends changes with one SYN.
    pub fn report(&mut self, report: &[u8], out: &mut impl FnMut(VirtioInputEvent)) -> bool {
        let report = match report {
            [HIDP_DATA_INPUT, rest @ ..] => rest,
            r => r,
        };
        let before = self.specials();
        let (old_mods, old_keys, old_media) = (self.mods, self.keys, self.media_mask);
        match report {
            [MAGIC_KBD_REPORT_ID, p @ ..] if p.len() >= 8 => {
                if p[2..8].iter().any(|u| (1..=3).contains(u)) {
                    return true; // roll-over or keyboard error: which keys are down is unknown
                }
                if let Some(&b) = p.get(8) {
                    self.special = b & 0x03;
                }
                let fn_down = self.fn_down();
                self.mods = p[0];
                // A key held across a Fn change keeps the code it was pressed with.
                let mut next = [0u16; 6];
                for (slot, &usage) in next.iter_mut().zip(&p[2..8]) {
                    if usage != 0 {
                        let code = self.remap(usage, fn_down);
                        let either = |k: &u16| *k != 0 && (self.remap(usage, false) == *k || self.remap(usage, true) == *k);
                        *slot = if old_keys.contains(&code) { code } else { old_keys.iter().copied().find(either).unwrap_or(code) };
                    }
                }
                self.keys = next;
            }
            [MAGIC_KBD_MEDIA_REPORT_ID, p @ ..] if !p.is_empty() => {
                self.media_mask = u16::from(p[0]) | (u16::from(*p.get(1).unwrap_or(&0) & 0x03) << 8);
            }
            [MAGIC_KBD_LEGACY_BT_REPORT_ID, p @ ..] if !p.is_empty() => self.legacy = p[0] & 0x18,
            [MAGIC_BATTERY_REPORT_ID, p @ ..] if p.len() >= 2 => {
                self.battery = MagicBattery { percent: p[1].min(100), charging: p[0] & 0x02 != 0, valid: true };
                return true;
            }
            _ => return false,
        }
        let mut sent = false;
        let mut key = |code: u16, down: bool| {
            if code != 0 {
                out(VirtioInputEvent::new(EV_KEY, code, i32::from(down)));
                sent = true;
            }
        };
        for (bit, &code) in MODIFIER_KEYS.iter().enumerate() {
            if (old_mods ^ self.mods) >> bit & 1 != 0 {
                key(code, self.mods >> bit & 1 != 0);
            }
        }
        for (i, &code) in old_keys.iter().enumerate() {
            if code != 0 && !self.keys.contains(&code) && !old_keys[..i].contains(&code) {
                key(code, false);
            }
        }
        for (i, &code) in self.keys.iter().enumerate() {
            if code != 0 && !old_keys.contains(&code) && !self.keys[..i].contains(&code) {
                key(code, true);
            }
        }
        // Fn and Eject also have media bits; those come out once, through `specials`.
        let shared = MEDIA_FN | MEDIA_EJECT;
        let changed = (old_media ^ self.media_mask) & !shared;
        for (bit, &code) in MEDIA_BITS.iter().enumerate() {
            if changed >> bit & 1 != 0 {
                key(code, self.media_mask >> bit & 1 != 0);
            }
        }
        let after = self.specials();
        for (i, code) in [KEY_FN, KEY_EJECTCD, KEY_SLEEP].into_iter().enumerate() {
            if before[i] != after[i] {
                key(code, after[i]);
            }
        }
        if sent {
            out(VirtioInputEvent::new(EV_SYN, 0, 0));
        }
        true
    }

    /// Releases every key, modifier, Fn and media key still down, then one SYN.
    pub fn release_all(&mut self, out: &mut impl FnMut(VirtioInputEvent)) {
        let mut sent = false;
        let mut key = |code: u16| {
            out(VirtioInputEvent::new(EV_KEY, code, 0));
            sent = true;
        };
        for (bit, &code) in MODIFIER_KEYS.iter().enumerate() {
            if self.mods >> bit & 1 != 0 {
                key(code);
            }
        }
        for (i, &code) in self.keys.iter().enumerate() {
            if code != 0 && !self.keys[..i].contains(&code) {
                key(code);
            }
        }
        for (bit, &code) in MEDIA_BITS.iter().enumerate() {
            if (self.media_mask & !(MEDIA_FN | MEDIA_EJECT)) >> bit & 1 != 0 {
                key(code);
            }
        }
        for (held, code) in self.specials().into_iter().zip([KEY_FN, KEY_EJECTCD, KEY_SLEEP]) {
            if held {
                key(code);
            }
        }
        if sent {
            out(VirtioInputEvent::new(EV_SYN, 0, 0));
        }
        let battery = self.battery;
        *self = Self { battery, ..Self::new(self.kind, self.fn_mode) };
    }
}

const BATTERY_NONE: MagicBattery = MagicBattery { percent: 0, charging: false, valid: false };

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::vec::Vec;

    /// A 9-byte contact from its fields (the inverse of `decode`).
    pub(crate) fn contact(id: u8, x: i16, y: i16, major: u8, pressure: u8, state: u8) -> [u8; 9] {
        let rx = (x as u16) & 0x1FFF;
        let ry = (y.wrapping_neg() as u16) & 0x1FFF;
        [
            rx as u8,
            ((rx >> 8) as u8 & 0x1F) | ((ry as u8 & 0x07) << 5),
            (ry >> 3) as u8,
            ((ry >> 11) as u8 & 0x03) | state,
            major,
            major / 2,
            0x2A,
            pressure,
            id | (6 << 5),
        ]
    }

    #[test]
    fn apple_magic_trackpad2_9byte_contact_signed_xy_pressure_id_and_f7_coalesced() {
        assert_eq!(identify_apple_magic(0x05AC, 0x0265).unwrap().kind, AppleMagicKind::Trackpad2);
        assert_eq!(identify_apple_magic(0x004C, 0x0324).unwrap().kind, AppleMagicKind::Trackpad2);
        assert_eq!(identify_apple_magic(0x004C, 0x0267).unwrap().kind, AppleMagicKind::KeyboardGen2);
        assert_eq!(identify_apple_magic(0x05AC, 0x0322).unwrap().kind, AppleMagicKind::KeyboardAppleSilicon);
        assert!(identify_apple_magic(0x1209, 0x0265).is_none() && identify_apple_magic(0x05AC, 0x1234).is_none());
        assert!(is_apple_magic_usb(0x05AC, 0x0324) && !is_apple_magic_usb(0x004C, 0x0324));

        // Sign extension at both ends of the 13-bit range, and the Y flip to screen-down.
        let c = MagicContact::decode(&contact(9, -3678, 3934, 40, 77, 0x80));
        assert_eq!((c.id, c.x, c.y, c.touch_major, c.touch_minor), (9, -3678, 3934, 40, 20), "fields");
        assert_eq!((c.size, c.pressure, c.orientation, c.state), (0x2A, 77, 2, TouchState::Touching), "fields");
        assert!(c.is_active());
        let raw = [0x00, 0x10, 0x00, 0x00, 0, 0, 0, 0, 0x0F];
        let c = MagicContact::decode(&raw);
        assert_eq!((c.x, c.y, c.id, c.orientation, c.state), (-4096, 0, 15, -4, TouchState::None), "x min");
        let raw = [0, 0, 0, 0x02 | 0x40, 0, 0, 0, 0, 0xE0];
        let c = MagicContact::decode(&raw);
        assert_eq!((c.y, c.orientation, c.state, c.raw_state), (4096, 3, TouchState::Lifting, 4));
        assert_eq!(MagicContact::decode(&[0, 0, 0, 0x10, 0, 0, 0, 0, 0]).state, TouchState::Hover);
        assert!(!MagicContact::decode(&contact(1, 0, 0, 0, 0, 0x80)).is_active(), "touching needs area or pressure");

        // USB 0x44: 12-byte header; BT 0x31: 4-byte header.
        let a = contact(1, 100, -200, 30, 50, 0x80);
        let b = contact(2, -300, 400, 31, 51, 0x80);
        let mut usb = Vec::from([0x44, 0x01, 0, 0, 0, 0, 0, 0, 0, 0xC0, 0x02, 0x01]);
        usb.extend(a);
        usb.extend(b);
        let f = parse_trackpad_report(&usb).unwrap();
        assert!(f.clicked);
        assert_eq!((f.count, f.timestamp_ticks), (2, 3 | (2 << 2) | (1 << 10)), "usb header");
        assert_eq!((f.contacts()[0].x, f.contacts()[0].y, f.contacts()[1].id), (100, -200, 2));
        let mut bt = Vec::from([0x31, 0x40, 0x01, 0x00]);
        bt.extend(b);
        let f = parse_trackpad_report(&bt).unwrap();
        assert!(!f.clicked);
        assert_eq!((f.count, f.timestamp_ticks, f.contacts()[0].x), (1, 1 | (1 << 2), -300), "bt header");
        assert_eq!(parse_trackpad_report(&[0x31, 0, 0, 0]).unwrap().count, 0, "no fingers");
        let mut alt = usb.clone();
        alt[0] = MAGIC_TP2_USB_REPORT_ID_ALT;
        assert_eq!(parse_trackpad_report(&alt).unwrap().count, 2);

        // Truncated, bad tails and other report IDs never panic and decode nothing.
        for bad in [&usb[..11], &usb[..20], &bt[..3], &bt[..12], &[0x29, 0, 0, 0][..], &[][..]] {
            assert_eq!(parse_trackpad_report(bad), None, "rejects {bad:?}");
        }
        // More than 16 contacts: the first 16.
        let mut many = Vec::from([0x31, 0, 0, 0]);
        for i in 0..18 {
            many.extend(contact(i & 15, i16::from(i), 0, 1, 1, 0x80));
        }
        assert_eq!(parse_trackpad_report(&many).unwrap().count, 16);

        // 0xF7: two sub-reports, each with its own ID; nesting and bad lengths are refused.
        let mut double = Vec::from([0xF7, bt.len() as u8]);
        double.extend(&bt);
        double.extend([0x31, 0x01, 0, 0]);
        double.extend(a);
        let mut frames = Vec::new();
        assert_eq!(for_each_trackpad_frame(&double, &mut |f| frames.push(*f)), 2);
        assert_eq!((frames[0].contacts()[0].id, frames[1].contacts()[0].id, frames[1].clicked), (2, 1, true));
        let mut nested = Vec::from([0xF7, double.len() as u8]);
        nested.extend(&double);
        assert_eq!(for_each_trackpad_frame(&nested, &mut |_| panic!("nested 0xF7")), 0);
        assert_eq!(for_each_trackpad_frame(&[0xF7, 200, 0x31, 0, 0, 0], &mut |_| panic!("len1")), 0);
        assert_eq!(for_each_trackpad_frame(&[0xF7], &mut |_| panic!("short")), 0);
        assert_eq!(for_each_trackpad_frame(&usb, &mut |_| {}), 1);
    }

    fn key(code: u16, v: i32) -> VirtioInputEvent {
        VirtioInputEvent::new(EV_KEY, code, v)
    }
    const SYN: VirtioInputEvent = VirtioInputEvent::new(EV_SYN, 0, 0);

    fn feed(k: &mut AppleMagicKeyboard, r: &[u8]) -> Vec<VirtioInputEvent> {
        let mut ev = Vec::new();
        assert!(k.report(r, &mut |e| ev.push(e)), "accepts {r:?}");
        ev
    }

    #[test]
    fn apple_magic_keyboard_fn_layer_media_and_battery_reports() {
        // Gen2: Fn is bit 0 of byte 8, Eject bit 1.
        let mut k = AppleMagicKeyboard::new(AppleMagicKind::KeyboardGen2, FnMode::MediaDefault);
        assert_eq!(feed(&mut k, &[1, 0, 0, 0, 0, 0, 0, 0, 0, 0x01]), [key(KEY_FN, 1), SYN], "gen2 fn");
        assert_eq!(feed(&mut k, &[1, 0, 0, 0x2A, 0, 0, 0, 0, 0, 0x01]), [key(111, 1), SYN], "fn+backspace");
        // Fn let go while Backspace stays down: the key keeps the code it was pressed with.
        assert_eq!(feed(&mut k, &[1, 0, 0, 0x2A, 0, 0, 0, 0, 0, 0x00]), [key(KEY_FN, 0), SYN]);
        assert_eq!(feed(&mut k, &[1, 0, 0, 0, 0, 0, 0, 0, 0, 0x02]), [key(111, 0), key(KEY_EJECTCD, 1), SYN]);
        let arrows = [0xA1, 1, 0, 0, 0x50, 0x4F, 0x52, 0x51, 0x28, 0, 0x01];
        assert_eq!(
            feed(&mut k, &arrows),
            [key(102, 1), key(107, 1), key(104, 1), key(109, 1), key(96, 1), key(KEY_FN, 1), key(KEY_EJECTCD, 0), SYN],
            "fn+arrows, fn+return, via the HIDP prefix"
        );
        assert_eq!(feed(&mut k, &[1, 0, 0, 1, 1, 1, 1, 1, 1, 0]), [], "roll-over changes nothing");
        // F-row: media by default, F-keys with Fn; the other way round in FKeysDefault.
        assert_eq!(feed(&mut k, &[1, 0, 0, 0x3A, 0x45, 0, 0, 0, 0, 0x01]).len(), 8);
        assert!(k.keys.contains(&59) && k.keys.contains(&88), "Fn+F1/F12 = F1/F12");
        let mut ev = Vec::new();
        k.release_all(&mut |e| ev.push(e));
        assert_eq!(ev, [key(59, 0), key(88, 0), key(KEY_FN, 0), SYN], "release_all");
        assert_eq!(feed(&mut k, &[1, 0, 0, 0x3A, 0x45, 0, 0, 0, 0, 0]), [key(224, 1), key(115, 1), SYN]);
        k.release_all(&mut |_| {});
        k.set_fn_mode(FnMode::FKeysDefault);
        assert_eq!(feed(&mut k, &[1, 0x02, 0, 0x3B, 0, 0, 0, 0, 0, 0]), [key(42, 1), key(60, 1), SYN], "shift+F2");
        assert_eq!(feed(&mut k, &[1, 0, 0, 0x40, 0, 0, 0, 0, 0, 0x01]).len(), 5, "fn+F7");
        assert!(k.keys.contains(&KEY_PREVIOUSSONG));
        k.release_all(&mut |_| {});
        // An 8-byte report (no Fn byte) still types.
        assert_eq!(feed(&mut k, &[1, 0, 0, 4, 0, 0, 0, 0, 0]), [key(30, 1), SYN]);

        // Apple Silicon: Fn is bit 1, Lock bit 0; report 0x02 media; 0x11 legacy; 0x47 battery.
        let mut k = AppleMagicKeyboard::new(AppleMagicKind::KeyboardAppleSilicon, FnMode::MediaDefault);
        assert_eq!(feed(&mut k, &[1, 0, 0, 0, 0, 0, 0, 0, 0, 0x01]), [key(KEY_SLEEP, 1), SYN], "lock");
        assert_eq!(feed(&mut k, &[1, 0, 0, 0x2A, 0, 0, 0, 0, 0, 0x02]), [key(111, 1), key(KEY_FN, 1), key(KEY_SLEEP, 0), SYN]);
        assert_eq!(feed(&mut k, &[0xA1, 2, 0x89, 0x02]), [key(224, 1), key(164, 1), key(115, 1), SYN], "media");
        assert_eq!(feed(&mut k, &[2, 0x88, 0x02]), [key(224, 0), SYN], "media fn already held");
        assert_eq!(feed(&mut k, &[0x11, 0x18]), [key(KEY_EJECTCD, 1), SYN], "legacy eject");
        assert_eq!(k.battery(), MagicBattery::default());
        assert_eq!(feed(&mut k, &[0x47, 0x02, 140]), []);
        assert_eq!(k.battery(), MagicBattery { percent: 100, charging: true, valid: true }, "battery");
        assert_eq!(feed(&mut k, &[0xA1, 0x47, 0x00, 64]), []);
        assert_eq!(k.battery(), MagicBattery { percent: 64, charging: false, valid: true });
        let mut ev = Vec::new();
        k.release_all(&mut |e| ev.push(e));
        assert_eq!(ev, [key(111, 0), key(164, 0), key(115, 0), key(KEY_FN, 0), key(KEY_EJECTCD, 0), SYN]);
        ev.clear();
        k.release_all(&mut |e| ev.push(e));
        assert!(ev.is_empty(), "nothing left held");
        assert!(k.battery().valid, "battery survives release_all");
        for bad in [&[0x01, 0, 0][..], &[0x47, 1], &[0x02], &[0x31, 0, 0, 0], &[]] {
            assert!(!k.report(bad, &mut |_| panic!("event from {bad:?}")));
        }
    }
}
