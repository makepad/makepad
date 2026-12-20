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
use makepad_os_core::abi::{VirtioInputEvent, EV_REL, EV_SYN};
use makepad_os_apple_core::apple_magic::{
    for_each_trackpad_frame, AppleMagicKeyboard, AppleMagicModel, FnMode, MagicBattery, MAGIC_BATTERY_REPORT_ID,
    MAGIC_TP2_BT_MT_ENABLE, MAGIC_TRACKPAD_CONFIG,
};
use makepad_os_core::touchpad_gesture::TouchpadGestureEngine;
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
/// Give a silent SET_PROTOCOL the controller's usual two-second reply window.
pub(super) const PROTOCOL_TIMEOUT_MS: u32 = 2_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TrackpadSetup {
    control_cid: u16,
    since_ms: u32,
    confirmed: bool,
}

/// One measured pointer displacement can outlive an early Bluetooth delivery.
/// The first motion is immediate. A new report or button always drains the
/// previous displacement before processing the new one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TrackpadMotion {
    last: Option<(u32, u32)>,
    pending: [i32; 2],
    due: u32,
}

impl TrackpadMotion {
    const EMPTY: Self = Self { last: None, pending: [0; 2], due: 0 };

    fn flush(&mut self, out: &mut impl FnMut(VirtioInputEvent)) {
        if self.pending == [0; 2] { return; }
        for (code, value) in core::mem::take(&mut self.pending).into_iter().enumerate() {
            if value != 0 {
                out(VirtioInputEvent::new(EV_REL, code as u16, value));
            }
        }
        out(VirtioInputEvent::new(EV_SYN, 0, 0));
    }

    fn delay(&mut self, now: u32, ticks: u32) -> u32 {
        let Some((prev, stamp)) = self.last.replace((now, ticks)) else { return 0 };
        let elapsed = now.wrapping_sub(prev);
        // The 18-bit sensor clock measures about 6 ms per tick. Only bridge
        // compressed intervals between adjacent samples. Ordinary motion, a
        // pause, repeated ticks and clock resets incur no additional wait.
        let dt = ticks.wrapping_sub(stamp) & 0x3ffff;
        if (1..=2).contains(&dt) && elapsed < REPORT_MS && elapsed * 2 < dt * 6 {
            (dt * 6 - elapsed).min(REPORT_MS)
        } else {
            0
        }
    }
}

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
    motion: TrackpadMotion,
    setup: Option<TrackpadSetup>,
}

impl Default for BtHid {
    fn default() -> Self {
        Self::new()
    }
}

impl BtHid {
    /// A plain boot-protocol keyboard or mouse.
    pub const fn new() -> Self {
        Self { kbd: KbdState::new(), mouse_buttons: 0, model: None, magic: Magic::None, now_ms: 0, motion: TrackpadMotion::EMPTY, setup: None }
    }

    /// A device whose Device ID record named it; Apple Magic models get their own decoders.
    pub const fn new_for_device(model: Option<AppleMagicModel>) -> Self {
        let magic = match model {
            Some(m) if m.is_trackpad() => {
                Magic::Trackpad(TouchpadGestureEngine::new(MAGIC_TRACKPAD_CONFIG), MagicBattery {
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

    fn protocol(&self) -> [u8; 1] {
        match self.magic {
            Magic::None => Self::control_setup(),
            Magic::Keyboard(_) | Magic::Trackpad(..) => [HIDP_SET_PROTOCOL_REPORT],
        }
    }

    /// Ordered setup messages. The controller waits for SET_PROTOCOL before
    /// enabling multitouch because HIDP handshakes carry no transaction ID.
    pub fn control_setup_messages(&self) -> Vec<Vec<u8>> {
        let mut messages = vec![self.protocol().to_vec()];
        if self.touchpad().is_some() {
            messages.push(MAGIC_TP2_BT_MT_ENABLE.to_vec());
        }
        messages
    }

    pub(super) fn begin_control(&mut self, control_cid: u16, now_ms: u32) -> Option<[u8; 1]> {
        // SDP completion and control Opened can refer to the same channel in one poll.
        if self.setup.is_some_and(|s| s.control_cid == control_cid) {
            return None;
        }
        self.setup = self.touchpad().map(|_| TrackpadSetup { control_cid, since_ms: now_ms, confirmed: false });
        Some(self.protocol())
    }

    pub(super) fn control_reply(&mut self, cid: u16, payload: &[u8]) {
        if let Some(setup) = self.setup.as_mut().filter(|s| s.control_cid == cid) {
            if payload == [0x00] { // HIDP HANDSHAKE success
                setup.confirmed = true;
            }
        }
    }

    pub(super) fn pending_enable(&self, now_ms: u32) -> Option<(u16, &'static [u8])> {
        let setup = self.setup?;
        (setup.confirmed || now_ms.wrapping_sub(setup.since_ms) >= PROTOCOL_TIMEOUT_MS)
            .then_some((setup.control_cid, &MAGIC_TP2_BT_MT_ENABLE))
    }

    pub(super) fn finish_control(&mut self, cid: u16) {
        if self.setup.is_some_and(|s| s.control_cid == cid) {
            self.setup = None;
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
        self.interrupt(msg, now_ms, false, out)
    }

    /// Only the Classic host has a periodic clock to deliver a final motion in silence.
    pub(super) fn on_classic_interrupt(&mut self, msg: &[u8], now_ms: u32, out: &mut impl FnMut(VirtioInputEvent)) -> bool {
        self.interrupt(msg, now_ms, true, out)
    }

    pub(super) fn release_motion_at(&mut self, now_ms: u32, out: &mut impl FnMut(VirtioInputEvent)) {
        if self.motion.pending != [0; 2] && now_ms.wrapping_sub(self.motion.due) as i32 >= 0 {
            self.motion.flush(out);
        }
    }

    fn interrupt(&mut self, msg: &[u8], now_ms: u32, timed: bool, out: &mut impl FnMut(VirtioInputEvent)) -> bool {
        self.now_ms = now_ms;
        let [HIDP_DATA_INPUT, report @ ..] = msg else { return false };
        match &mut self.magic {
            Magic::Trackpad(e, battery) => match report {
                [MAGIC_BATTERY_REPORT_ID, flags, percent, ..] => {
                    *battery = MagicBattery { percent: (*percent).min(100), charging: flags & 0x02 != 0, valid: true };
                    return true;
                }
                _ => {
                    let motion = &mut self.motion;
                    if for_each_trackpad_frame(report, &mut |f| {
                        motion.flush(out);
                        let prev = e.last_frame();
                        let continuing = timed && f.clicked == prev.clicked && matches!((prev.contacts(), f.contacts()),
                            ([a], [b]) if a.id == b.id && a.is_active() && b.is_active());
                        if !continuing {
                            motion.last = None;
                            e.process_frame(&f.into(), now_ms, out);
                            return;
                        }
                        let delay = motion.delay(now_ms, f.timestamp_ticks);
                        motion.due = now_ms.wrapping_add(delay);
                        e.process_frame(&f.into(), now_ms, &mut |ev| {
                            match (ev.event_type, ev.code) {
                                (EV_REL, axis @ 0..=1) if delay != 0 => motion.pending[axis as usize] = ev.value,
                                (EV_SYN, 0) if motion.pending != [0; 2] => (),
                                _ => out(ev),
                            }
                        });
                    }) > 0 {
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
        self.motion.flush(out);
        self.motion.last = None;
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
    use makepad_os_core::abi::EV_KEY;
    use makepad_os_apple_core::apple_magic::identify_apple_magic;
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
    fn trackpad_control_matches_the_cid_and_expires_across_clock_wrap() {
        let mut h = BtHid::new_for_device(identify_apple_magic(0x004c, 0x0265));
        let start = u32::MAX - 100;
        assert_eq!(h.begin_control(13, start), Some([0x71]));
        assert_eq!(h.begin_control(13, start + 1), None);
        h.control_reply(14, &[0x00]);
        h.finish_control(14);
        let deadline = start.wrapping_add(PROTOCOL_TIMEOUT_MS);
        assert!(h.pending_enable(deadline - 1).is_none());
        assert_eq!(h.pending_enable(deadline), Some((13, &MAGIC_TP2_BT_MT_ENABLE[..])));
        h.finish_control(13);
        assert!(h.pending_enable(deadline).is_none());
    }

    #[test]
    fn classic_pointer_spaces_early_samples_but_never_delays_a_button() {
        let mut h = BtHid::new_for_device(identify_apple_magic(0x004c, 0x0265));
        let feed = |h: &mut BtHid, now, ticks: u32, x, clicked| {
            let mut msg = bt(clicked, &[(2, x, x)]);
            msg[2] |= (ticks << 6) as u8;
            msg[3] = (ticks >> 2) as u8;
            msg[4] = (ticks >> 10) as u8;
            let mut events = Vec::new();
            assert!(h.on_classic_interrupt(&msg, now, &mut |e| events.push(e)));
            events
        };
        let syn = VirtioInputEvent::new(EV_SYN, 0, 0);
        let step = [VirtioInputEvent::new(EV_REL, 0, 55), VirtioInputEvent::new(EV_REL, 1, 55), syn];
        assert!(feed(&mut h, u32::MAX - 12, 0x3fffe, 0, false).is_empty());
        assert_eq!(feed(&mut h, u32::MAX - 3, 0x3ffff, 280, false), step);
        assert!(feed(&mut h, u32::MAX - 2, 0, 560, false).is_empty());
        let mut due = Vec::new();
        h.release_motion_at(1, &mut |e| due.push(e));
        assert!(due.is_empty());
        h.release_motion_at(2, &mut |e| due.push(e));
        h.release_motion_at(3, &mut |e| due.push(e));
        assert_eq!(due, step, "both axes exactly once across two clock wraps");
        assert_eq!(feed(&mut h, 30, 2, 840, false), step);
        assert!(feed(&mut h, 31, 4, 1120, false).is_empty());
        let pressed = feed(&mut h, 32, 5, 1120, true);
        assert_eq!(&pressed[..3], &step);
        assert_eq!(&pressed[3..], &[VirtioInputEvent::new(EV_KEY, 0x110, 1), syn]);
        h.release_motion_at(40, &mut |_| panic!("delayed past press"));
        assert_eq!(feed(&mut h, 41, 5, 1400, true), step, "steady drag");
        assert!(feed(&mut h, 42, 6, 1680, true).is_empty());
        let mut disconnected = Vec::new();
        h.release_all(&mut |ev| disconnected.push(ev));
        assert_eq!(&disconnected[..3], &step);
        assert_eq!(&disconnected[3..], &[VirtioInputEvent::new(EV_KEY, 0x110, 0), syn]);
        h.release_motion_at(60, &mut |_| panic!("delayed past disconnect"));
    }

    #[test]
    fn magic_trackpad_preserves_wide_finger_motion_and_filters_palms() {
        let mut h = BtHid::new_for_device(identify_apple_magic(0x004c, 0x0265));
        let mut events = Vec::new();
        // Alternating state nibbles and a stable tracking ID during a single stroke.
        for i in 0..52 {
            let mut msg = bt(false, &[(8, i * 120 - 3100, 0)]);
            msg[8] |= ((i & 1) as u8) << 4;
            msg[9] = if i % 2 == 0 { 173 } else { 174 };
            msg[12] = 48;
            assert!(h.on_interrupt(&msg, &mut |e| events.push(e)));
        }
        assert_eq!(events.iter().filter(|e| e.event_type == EV_REL && e.code == 0 && e.value > 0).count(), 51);
        assert_eq!(events.iter().filter(|e| e.event_type == EV_SYN).count(), 51);
        assert!(!events.iter().any(|e| e.event_type == EV_KEY));
        events.clear();
        for x in [0, 300, 600] {
            let mut msg = bt(false, &[(8, x, 0)]);
            msg[9] = 250;
            assert!(h.on_interrupt(&msg, &mut |e| events.push(e)));
        }
        assert!(events.is_empty());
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
