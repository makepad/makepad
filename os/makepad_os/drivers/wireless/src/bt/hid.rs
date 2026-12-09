//! Bluetooth HID keyboards, mice and Apple Magic devices (HID Profile, HIDP) as input events.
//!
//! A plain device is asked for the boot protocol on its control channel (PSM 0x11), so reports
//! on the interrupt channel (PSM 0x13) have the fixed boot layouts: `0xA1` (DATA, input),
//! report id 1 and the 8-byte keyboard report, or report id 2 and the 3+ byte mouse report.
//! Devices that keep sending report-protocol reports with ids 1 and 2 in the same layouts (most
//! do) work as well. Both become evdev-coded `VirtioInputEvent`s through
//! `makepad_os_core::usb`, the same code USB boot keyboards and mice go through.
//!
//! An Apple Magic Keyboard or Magic Trackpad 2/3 (known from its Device ID, see
//! [`BtHid::new_for_device`]) stays in the report protocol instead, and a trackpad is told to
//! send multitouch reports (Feature report 0xF1). Their reports go through the same decoders
//! and gesture engine as the wired ones (`makepad_os_core::{apple_magic, touchpad_gesture}`).
//!
//! Cost per report: at most 21 events and two passes over 6 bytes for a keyboard; O(16) over
//! the contacts of a trackpad frame (two frames for a coalesced `0xF7` report).
#![forbid(unsafe_code)]

use alloc::{vec, vec::Vec};
use makepad_os_core::abi::VirtioInputEvent;
use makepad_os_core::apple_magic::{
    for_each_trackpad_frame, AppleMagicKeyboard, AppleMagicModel, FnMode, MagicBattery, MAGIC_BATTERY_REPORT_ID,
    MAGIC_TP2_BT_MT_ENABLE,
};
use makepad_os_core::touchpad_gesture::{TouchpadConfig, TouchpadGestureEngine};
use makepad_os_core::usb::{mouse_release_all, mouse_report, KbdState};

/// HIDP transaction header: DATA on the input report type.
pub const HIDP_DATA_INPUT: u8 = 0xA1;
/// HIDP SET_PROTOCOL with parameter 0: boot protocol.
pub const HIDP_SET_PROTOCOL_BOOT: u8 = 0x70;
/// HIDP SET_PROTOCOL with parameter 1: report protocol.
pub const HIDP_SET_PROTOCOL_REPORT: u8 = 0x71;
pub const REPORT_ID_KEYBOARD: u8 = 1;
pub const REPORT_ID_MOUSE: u8 = 2;
/// How much time one `on_interrupt` stands for when the caller has no clock.
const REPORT_MS: u32 = 8;

/// The Apple Magic decoder of a device known by its Device ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Magic {
    None,
    Trackpad(TouchpadGestureEngine, MagicBattery),
    Keyboard(AppleMagicKeyboard),
}

/// One HID device's input state: keys and buttons it holds down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BtHid {
    kbd: KbdState,
    mouse_buttons: u8,
    model: Option<AppleMagicModel>,
    magic: Magic,
    now_ms: u32,
}

impl Default for BtHid {
    fn default() -> Self {
        Self::new()
    }
}

impl BtHid {
    /// A plain boot-protocol keyboard or mouse.
    pub const fn new() -> Self {
        Self { kbd: KbdState::new(), mouse_buttons: 0, model: None, magic: Magic::None, now_ms: 0 }
    }

    /// A device whose Device ID record named it; Apple Magic models get their own decoders.
    pub const fn new_for_device(model: Option<AppleMagicModel>) -> Self {
        let magic = match model {
            Some(m) if m.is_trackpad() => {
                Magic::Trackpad(TouchpadGestureEngine::new(TouchpadConfig::DEFAULT), MagicBattery {
                    percent: 0,
                    charging: false,
                    valid: false,
                })
            }
            Some(m) => Magic::Keyboard(AppleMagicKeyboard::new(m.kind, FnMode::MediaDefault)),
            None => Magic::None,
        };
        Self { magic, model, ..Self::new() }
    }

    /// What to send on the control channel of a plain device once it is open.
    pub const fn control_setup() -> [u8; 1] {
        [HIDP_SET_PROTOCOL_BOOT]
    }

    /// Every message to send on this device's control channel once it is open, in order: the
    /// boot protocol for a plain device; the report protocol for a Magic Keyboard; the report
    /// protocol and the multitouch enable for a Magic Trackpad.
    pub fn control_setup_messages(&self) -> Vec<Vec<u8>> {
        match self.magic {
            Magic::None => vec![Self::control_setup().to_vec()],
            Magic::Keyboard(_) => vec![vec![HIDP_SET_PROTOCOL_REPORT]],
            Magic::Trackpad(..) => vec![vec![HIDP_SET_PROTOCOL_REPORT], MAGIC_TP2_BT_MT_ENABLE.to_vec()],
        }
    }

    pub const fn model(&self) -> Option<AppleMagicModel> {
        self.model
    }

    /// The last battery report of an Apple Magic device.
    pub fn battery(&self) -> Option<MagicBattery> {
        match &self.magic {
            Magic::None => None,
            Magic::Trackpad(_, battery) => Some(*battery),
            Magic::Keyboard(k) => Some(k.battery()),
        }
    }

    /// A Magic Trackpad's gesture state (last frame, settings).
    pub fn touchpad(&self) -> Option<&TouchpadGestureEngine> {
        match &self.magic {
            Magic::Trackpad(e, _) => Some(e),
            _ => None,
        }
    }

    /// `on_interrupt_at` for callers without a clock: each message stands for 8 ms.
    pub fn on_interrupt(&mut self, msg: &[u8], out: &mut impl FnMut(VirtioInputEvent)) -> bool {
        let now_ms = self.now_ms.wrapping_add(REPORT_MS);
        self.on_interrupt_at(msg, now_ms, out)
    }

    /// One interrupt-channel message at monotonic time `now_ms` (which times trackpad taps and
    /// clicks). `false` when it is not an input report this device makes (ignored).
    pub fn on_interrupt_at(&mut self, msg: &[u8], now_ms: u32, out: &mut impl FnMut(VirtioInputEvent)) -> bool {
        self.now_ms = now_ms;
        let [HIDP_DATA_INPUT, report @ ..] = msg else { return false };
        match &mut self.magic {
            Magic::Trackpad(e, battery) => match report {
                [MAGIC_BATTERY_REPORT_ID, flags, percent, ..] => {
                    *battery = MagicBattery { percent: (*percent).min(100), charging: flags & 0x02 != 0, valid: true };
                    return true;
                }
                _ => {
                    if for_each_trackpad_frame(report, &mut |f| e.process_frame(f, now_ms, out)) > 0 {
                        return true;
                    }
                }
            },
            Magic::Keyboard(k) => return k.report(report, out),
            Magic::None => {}
        }
        match report {
            [REPORT_ID_KEYBOARD, r @ ..] if r.len() >= 8 => {
                self.kbd.report(&r[..8], out);
                true
            }
            [REPORT_ID_MOUSE, r @ ..] if r.len() >= 3 => {
                mouse_report(&mut self.mouse_buttons, r, out);
                true
            }
            _ => false,
        }
    }

    /// A coasting step of a Magic Trackpad's two-finger scroll after lift (about every 8 ms);
    /// `true` while it coasts.
    pub fn tick_momentum(&mut self, dt_ms: u32, out: &mut impl FnMut(VirtioInputEvent)) -> bool {
        match &mut self.magic {
            Magic::Trackpad(e, _) => e.tick_momentum(dt_ms, out),
            _ => false,
        }
    }

    /// The device went away: every key and button still down is released.
    pub fn release_all(&mut self, out: &mut impl FnMut(VirtioInputEvent)) {
        self.kbd.release_all(out);
        mouse_release_all(&mut self.mouse_buttons, out);
        match &mut self.magic {
            Magic::Trackpad(e, _) => e.release_all(out),
            Magic::Keyboard(k) => k.release_all(out),
            Magic::None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::abi::{EV_KEY, EV_REL, EV_SYN};
    use makepad_os_core::apple_magic::identify_apple_magic;
    use makepad_os_core::driver::{parse_driver_manifest, verify_driver_safety, DriverExecutionMode, SandboxPolicy};

    /// A touching 9-byte Magic Trackpad contact (the inverse of `MagicContact::decode`).
    fn contact(id: u8, x: i16, y: i16) -> [u8; 9] {
        let (rx, ry) = ((x as u16) & 0x1fff, (y.wrapping_neg() as u16) & 0x1fff);
        let b1 = ((rx >> 8) as u8 & 0x1f) | ((ry as u8 & 7) << 5);
        [rx as u8, b1, (ry >> 3) as u8, ((ry >> 11) as u8 & 3) | 0x80, 30, 15, 20, 60, id | 0x80]
    }
    /// `[0xA1, 0x31, header, contacts..]`.
    fn bt(clicked: bool, fingers: &[(u8, i16, i16)]) -> Vec<u8> {
        let mut m = vec![HIDP_DATA_INPUT, 0x31, u8::from(clicked), 0, 0];
        for &(id, x, y) in fingers {
            m.extend(contact(id, x, y));
        }
        m
    }

    #[test]
    fn bt_hid_magic_trackpad_sends_report_mode_and_f1_enable_and_decodes_31() {
        let manifest = parse_driver_manifest(include_str!("../../driver.toml"), "/drivers/wireless").unwrap();
        let shipped = include_str!("hid.rs").split("#[cfg(test)]").next().unwrap();
        assert_eq!(
            verify_driver_safety(SandboxPolicy::EnforceSafe, &manifest, &[("src/bt/hid.rs", shipped.as_bytes())]),
            Ok(DriverExecutionMode::SandboxedSafe)
        );
        let rel = |code, v| VirtioInputEvent::new(EV_REL, code, v);
        let key = |code, v| VirtioInputEvent::new(EV_KEY, code, v);
        let syn = VirtioInputEvent::new(EV_SYN, 0, 0);

        // Setup on the control channel; plain devices keep the boot protocol.
        let trackpad = identify_apple_magic(0x004c, 0x0265);
        let mut h = BtHid::new_for_device(trackpad);
        assert_eq!(h.control_setup_messages(), [vec![0x71], vec![0x53, 0xF1, 0x02, 0x01]]);
        let keyboard = identify_apple_magic(0x004c, 0x029c);
        assert_eq!(BtHid::new_for_device(keyboard).control_setup_messages(), [vec![0x71]]);
        assert_eq!(BtHid::new().control_setup_messages(), [vec![0x70]]);
        assert_eq!(BtHid::new_for_device(None), BtHid::new());
        assert_eq!(BtHid::control_setup(), [0x70]);

        // 0x31 frames: one finger moves the pointer, two fingers click right.
        let mut events = Vec::new();
        let feed = |h: &mut BtHid, t: u32, m: &[u8]| {
            let mut ev = Vec::new();
            assert!(h.on_interrupt_at(m, t, &mut |e| ev.push(e)), "accepts {m:?}");
            ev
        };
        assert_eq!(feed(&mut h, 0, &bt(false, &[(1, 0, 0)])), []);
        assert_eq!(feed(&mut h, 11, &bt(false, &[(1, 150, 0)])), [rel(0, 29), syn], "150 counts at 2.75x");
        assert_eq!(feed(&mut h, 22, &bt(false, &[(1, 150, 0), (2, 600, 0)])), []);
        assert_eq!(feed(&mut h, 33, &bt(true, &[(1, 150, 0), (2, 600, 0)])), [key(0x111, 1), syn]);
        assert_eq!(h.touchpad().unwrap().last_frame().count, 2);
        h.release_all(&mut |e| events.push(e));
        assert_eq!(events, [key(0x111, 0), syn], "release_all lets go of the held click");

        // A coalesced 0xF7 report carries two frames; the scroll then coasts after lift.
        let mut h = BtHid::new_for_device(trackpad);
        feed(&mut h, 0, &bt(false, &[(1, 0, 0), (2, 500, 0)]));
        let (a, b) = (bt(false, &[(1, 0, 30), (2, 500, 30)]), bt(false, &[(1, 0, 60), (2, 500, 60)]));
        let double = [&[HIDP_DATA_INPUT, 0xF7, (a.len() - 1) as u8][..], &a[1..], &b[1..]].concat();
        assert_eq!(feed(&mut h, 11, &double), [rel(11, 60), syn, rel(11, 60), rel(8, 1), syn]);
        assert_eq!(feed(&mut h, 22, &bt(false, &[])), []);
        let mut coast = Vec::new();
        assert!(h.tick_momentum(8, &mut |e| coast.push(e)));
        assert!(coast.first().is_some_and(|e| e.code == 11 && e.value > 0), "coasts on: {coast:?}");

        // Battery, and messages that are not this device's input reports.
        assert_eq!(h.battery(), Some(MagicBattery::default()));
        assert!(feed(&mut h, 30, &[HIDP_DATA_INPUT, 0x47, 0x02, 87]).is_empty());
        assert_eq!(h.battery(), Some(MagicBattery { percent: 87, charging: true, valid: true }));
        for bad in [&[0x31, 0, 0, 0][..], &[HIDP_DATA_INPUT, 0x31, 0, 0, 0, 1], &[HIDP_DATA_INPUT], &[]] {
            assert!(!h.on_interrupt(bad, &mut |_| panic!("event from {bad:?}")));
        }

        // A Magic Keyboard: Fn + Up is Page Up; plain devices keep their boot decoding.
        let mut k = BtHid::new_for_device(keyboard);
        let ev = feed(&mut k, 0, &[HIDP_DATA_INPUT, 1, 0, 0, 0x52, 0, 0, 0, 0, 0, 0x02]);
        assert_eq!(ev, [key(104, 1), key(0x1d0, 1), syn]);
        let mut plain = BtHid::new();
        assert_eq!(feed(&mut plain, 0, &[HIDP_DATA_INPUT, 1, 0, 0, 4, 0, 0, 0, 0, 0]), [key(30, 1), syn]);
        assert_eq!(plain.battery(), None);
    }
}
