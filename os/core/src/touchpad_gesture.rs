//! Multitouch trackpad gestures as relative pointer, button and hi-res scroll events, driven by
//! hardware-neutral [`TouchFrame`] snapshots from any USB or Bluetooth multitouch trackpad.
//!
//! The window manager's evdev translator treats `ABS_MT_*` as an absolute touchscreen, so a
//! trackpad must speak `REL_X`/`REL_Y`, `BTN_LEFT`/`BTN_RIGHT` and the hi-res wheels:
//!
//! - one finger moves the pointer, with a piecewise-linear speed gain in Q8.8;
//! - two fingers scroll in 1/120-notch units (axis-locked), with the whole notches as
//!   `REL_WHEEL`/`REL_HWHEEL`, and coast on lift through [`TouchpadGestureEngine::tick_momentum`];
//! - a physical click is `BTN_LEFT`, or `BTN_RIGHT` with two fingers down; the button pressed is
//!   the one released, however the fingers change in between;
//! - a short still tap is a left click (one finger) or a right click (two);
//! - a three-finger swipe sends its configured key chord once per gesture;
//! - a contact wider than the palm threshold is ignored unless a click is held.
//!
//! No allocation, no floating point, no `unsafe`. Cost per frame: O(16) over the contacts.
#![forbid(unsafe_code)]

use crate::virtio::{VirtioInputEvent, EV_KEY, EV_REL, EV_SYN};

/// Maximum simultaneous contacts tracked per [`TouchFrame`].
pub const MAX_TOUCH_CONTACTS: usize = 16;

/// Hardware-neutral multitouch contact snapshot consumed by [`TouchpadGestureEngine`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TouchContact {
    pub id: u8,
    pub x: i16,
    pub y: i16,
    pub touch_major: u8,
    pub active: bool,
}

impl TouchContact {
    pub const EMPTY: Self = Self { id: 0, x: 0, y: 0, touch_major: 0, active: false };

    pub const fn is_active(&self) -> bool {
        self.active
    }
}

/// Hardware-neutral multitouch trackpad frame consumed by [`TouchpadGestureEngine`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TouchFrame {
    pub clicked: bool,
    pub timestamp_ticks: u32,
    pub count: u8,
    pub contacts: [TouchContact; MAX_TOUCH_CONTACTS],
}

impl TouchFrame {
    pub const EMPTY: Self = Self {
        clicked: false,
        timestamp_ticks: 0,
        count: 0,
        contacts: [TouchContact::EMPTY; MAX_TOUCH_CONTACTS],
    };

    pub fn contacts(&self) -> &[TouchContact] {
        &self.contacts[..usize::from(self.count).min(MAX_TOUCH_CONTACTS)]
    }
}

pub const REL_X: u16 = 0;
pub const REL_Y: u16 = 1;
pub const REL_HWHEEL: u16 = 6;
pub const REL_WHEEL: u16 = 8;
pub const REL_WHEEL_HI_RES: u16 = 11;
pub const REL_HWHEEL_HI_RES: u16 = 12;
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;

/// Hi-res wheel units per notch.
const NOTCH: i32 = 120;
/// Coasting starts above this speed and stops below the second (hi-res units/ms, Q8).
const MOMENTUM_START_Q8: i32 = 128;
const MOMENTUM_STOP_Q8: i32 = 16;
/// The cumulative cross-axis travel (counts) under which a scroll stays locked to one axis.
const AXIS_LOCK_COUNTS: i32 = 48;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchpadConfig {
    /// Content follows the fingers (macOS convention).
    pub natural_scroll: bool,
    pub tap_to_click: bool,
    /// Both the two-finger tap and the two-finger physical click are a right click.
    pub two_finger_right_click: bool,
    pub three_finger_swipe: bool,
    pub palm_major_threshold: u8,
    pub tap_max_ms: u32,
    /// How far (counts) a tap may travel and still be a tap.
    pub tap_max_travel_counts: i32,
    /// After a click, motion below `click_deadzone_counts` per frame is wobble, not movement.
    pub click_deadzone_ms: u32,
    pub click_deadzone_counts: i32,
    /// Counts per pixel at 1.0x gain.
    pub pointer_base_divisor: i32,
    /// Hi-res units per 16 counts of two-finger travel.
    pub scroll_hi_res_scale: i32,
    pub swipe_threshold_counts: i32,
    /// Velocity lost per 8 ms of coasting, Q8 (14 is about 5.5%).
    pub momentum_friction_q8: i32,
    pub swipe_left_chord: [u16; 2],
    pub swipe_right_chord: [u16; 2],
    pub swipe_up_chord: [u16; 2],
    pub swipe_down_chord: [u16; 2],
}

impl TouchpadConfig {
    pub const DEFAULT: Self = Self {
        natural_scroll: true,
        tap_to_click: true,
        two_finger_right_click: true,
        three_finger_swipe: true,
        palm_major_threshold: 85,
        tap_max_ms: 200,
        tap_max_travel_counts: 120,
        click_deadzone_ms: 80,
        click_deadzone_counts: 40,
        pointer_base_divisor: 14,
        scroll_hi_res_scale: 32,
        swipe_threshold_counts: 450,
        momentum_friction_q8: 14,
        swipe_left_chord: [125, 105],
        swipe_right_chord: [125, 106],
        swipe_up_chord: [125, 103],
        swipe_down_chord: [125, 108],
    };
}

impl Default for TouchpadConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The touch from the first finger down to the last one up, for tap detection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Tap {
    start_ms: u32,
    max_fingers: u8,
    travel: (i32, i32),
    moved: bool,
    clicked: bool,
}

/// Events out, with one `EV_SYN` closing whatever was sent since the last one.
struct Out<'a, F: FnMut(VirtioInputEvent)> {
    out: &'a mut F,
    dirty: bool,
}

impl<F: FnMut(VirtioInputEvent)> Out<'_, F> {
    fn send(&mut self, ty: u16, code: u16, value: i32) {
        (self.out)(VirtioInputEvent::new(ty, code, value));
        self.dirty = true;
    }
    fn syn(&mut self) {
        (self.out)(VirtioInputEvent::new(EV_SYN, 0, 0));
        self.dirty = false;
    }
    fn finish(mut self) {
        if self.dirty {
            self.syn();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchpadGestureEngine {
    cfg: TouchpadConfig,
    /// The kept contacts of the previous frame, by tracking ID.
    prev: [Option<(i16, i16)>; MAX_TOUCH_CONTACTS],
    prev_count: u8,
    prev_clicked: bool,
    last_ms: u32,
    held_btn: Option<u16>,
    click_deadzone_until_ms: u32,
    /// Sub-pixel pointer remainder, Q8.
    acc_q8: (i32, i32),
    /// Two-finger travel this gesture (counts), for the axis lock.
    scroll_sum: (i32, i32),
    /// Hi-res remainder below one unit (sixteenths) and below one notch (units).
    scroll_acc: (i32, i32),
    coarse_rem: (i32, i32),
    /// Scroll velocity, hi-res units per ms in Q8, and its sub-unit remainder while coasting.
    vel_q8: (i32, i32),
    coast_acc: (i32, i32),
    momentum: bool,
    tap: Option<Tap>,
    swipe: (i32, i32),
    swipe_fired: bool,
    last: TouchFrame,
}

const fn abs(v: i32) -> i32 {
    v.saturating_abs()
}

impl TouchpadGestureEngine {
    pub const fn new(cfg: TouchpadConfig) -> Self {
        Self {
            cfg,
            prev: [None; MAX_TOUCH_CONTACTS],
            prev_count: 0,
            prev_clicked: false,
            last_ms: 0,
            held_btn: None,
            click_deadzone_until_ms: 0,
            acc_q8: (0, 0),
            scroll_sum: (0, 0),
            scroll_acc: (0, 0),
            coarse_rem: (0, 0),
            vel_q8: (0, 0),
            coast_acc: (0, 0),
            momentum: false,
            tap: None,
            swipe: (0, 0),
            swipe_fired: false,
            last: TouchFrame::EMPTY,
        }
    }

    pub const fn config(&self) -> &TouchpadConfig {
        &self.cfg
    }
    pub fn set_config(&mut self, cfg: TouchpadConfig) {
        self.cfg = cfg;
    }
    /// Last decoded frame, for diagnostics and settings UI.
    pub fn last_frame(&self) -> &TouchFrame {
        &self.last
    }
    pub const fn momentum_active(&self) -> bool {
        self.momentum
    }

    /// Processes one decoded multitouch frame at monotonic time `now_ms`.
    pub fn process_frame(&mut self, frame: &TouchFrame, now_ms: u32, out: &mut impl FnMut(VirtioInputEvent)) {
        let cfg = self.cfg;
        let mut o = Out { out, dirty: false };

        // Contacts on the surface, palms dropped unless a click holds them, one per tracking ID.
        let mut cur = [None; MAX_TOUCH_CONTACTS];
        let mut n = 0u8;
        for c in frame.contacts() {
            let id = usize::from(c.id & 0x0F);
            if c.is_active() && (c.touch_major <= cfg.palm_major_threshold || self.held_btn.is_some()) && cur[id].is_none()
            {
                cur[id] = Some((c.x, c.y));
                n += 1;
            }
        }
        // The mean motion of the fingers that were down last frame too.
        let (mut sum, mut continuing) = ((0i32, 0i32), 0i32);
        for (c, p) in cur.iter().zip(&self.prev) {
            if let (Some(c), Some(p)) = (c, p) {
                sum.0 += i32::from(c.0) - i32::from(p.0);
                sum.1 += i32::from(c.1) - i32::from(p.1);
                continuing += 1;
            }
        }
        let (dx, dy) = if continuing > 0 { (sum.0 / continuing, sum.1 / continuing) } else { (0, 0) };
        let all_continuing = n > 0 && continuing == i32::from(n);

        // A landing finger stops coasting.
        if n > self.prev_count {
            self.stop_momentum();
        }

        // Physical click: the button pressed is the one released.
        if frame.clicked && !self.prev_clicked {
            let btn = if n >= 2 && cfg.two_finger_right_click { BTN_RIGHT } else { BTN_LEFT };
            if let Some(stale) = self.held_btn.replace(btn) {
                o.send(EV_KEY, stale, 0);
            }
            o.send(EV_KEY, btn, 1);
            self.click_deadzone_until_ms = now_ms.wrapping_add(cfg.click_deadzone_ms);
            if let Some(t) = &mut self.tap {
                t.clicked = true;
            }
            self.stop_momentum();
        } else if !frame.clicked && self.prev_clicked {
            if let Some(btn) = self.held_btn.take() {
                o.send(EV_KEY, btn, 0);
            }
        }

        // Tap tracking.
        if n > 0 {
            match &mut self.tap {
                None => {
                    self.tap = Some(Tap {
                        start_ms: now_ms,
                        max_fingers: n,
                        travel: (0, 0),
                        moved: false,
                        clicked: frame.clicked,
                    })
                }
                Some(t) => {
                    t.max_fingers = t.max_fingers.max(n);
                    t.travel = (t.travel.0.saturating_add(dx), t.travel.1.saturating_add(dy));
                    let limit = cfg.tap_max_travel_counts;
                    t.moved |= abs(t.travel.0) > limit || abs(t.travel.1) > limit;
                    t.clicked |= frame.clicked;
                }
            }
        }

        // Gesture starts.
        if n != self.prev_count {
            match n {
                2 => {
                    self.scroll_sum = (0, 0);
                    self.scroll_acc = (0, 0);
                    self.coarse_rem = (0, 0);
                    self.vel_q8 = (0, 0);
                }
                3 => self.swipe = (0, 0),
                _ => {}
            }
        }

        match n {
            1 if all_continuing => self.pointer(dx, dy, now_ms, &mut o),
            2 if all_continuing && self.held_btn.is_none() => self.scroll(dx, dy, now_ms, &mut o),
            3 if all_continuing => self.swipe(dx, dy, &mut o),
            _ => {}
        }

        // Two-finger scroll ends: coast if it was moving.
        if self.prev_count == 2 && n < 2 && self.held_btn.is_none() {
            self.momentum = abs(self.vel_q8.0).max(abs(self.vel_q8.1)) >= MOMENTUM_START_Q8;
            self.coast_acc = (0, 0);
        }

        // All fingers up: a short, still, unclicked touch is a tap.
        if n == 0 {
            if let Some(t) = self.tap.take() {
                let quick = now_ms.wrapping_sub(t.start_ms) <= cfg.tap_max_ms;
                if cfg.tap_to_click && !t.moved && !t.clicked && quick {
                    let btn = match t.max_fingers {
                        1 => Some(BTN_LEFT),
                        2 if cfg.two_finger_right_click => Some(BTN_RIGHT),
                        _ => None,
                    };
                    if let Some(btn) = btn {
                        if o.dirty {
                            o.syn();
                        }
                        o.send(EV_KEY, btn, 1);
                        o.syn();
                        o.send(EV_KEY, btn, 0);
                        o.syn();
                    }
                }
            }
            self.swipe_fired = false;
        }

        self.prev = cur;
        self.prev_count = n;
        self.prev_clicked = frame.clicked;
        self.last_ms = now_ms;
        self.last = *frame;
        o.finish();
    }

    fn pointer<F: FnMut(VirtioInputEvent)>(&mut self, dx: i32, dy: i32, now_ms: u32, o: &mut Out<'_, F>) {
        let cfg = &self.cfg;
        let d2 = dx * dx + dy * dy;
        let in_deadzone = (self.click_deadzone_until_ms.wrapping_sub(now_ms) as i32) > 0;
        let dz = cfg.click_deadzone_counts.clamp(0, 8192);
        if in_deadzone && d2 < dz * dz {
            return;
        }
        let v = (d2 as u32).isqrt() as i32;
        let gain_q8 = match v {
            ..=6 => 128,
            7..=24 => 128 + (v - 6) * 128 / 18,
            25..=120 => 256 + (v - 24) * 448 / 96,
            _ => 704,
        };
        let div = cfg.pointer_base_divisor.max(1);
        self.acc_q8.0 += dx * gain_q8 / div;
        self.acc_q8.1 += dy * gain_q8 / div;
        let px = (self.acc_q8.0 / 256, self.acc_q8.1 / 256);
        self.acc_q8 = (self.acc_q8.0 % 256, self.acc_q8.1 % 256);
        if px.0 != 0 {
            o.send(EV_REL, REL_X, px.0);
        }
        if px.1 != 0 {
            o.send(EV_REL, REL_Y, px.1);
        }
    }

    fn scroll<F: FnMut(VirtioInputEvent)>(&mut self, mut dx: i32, mut dy: i32, now_ms: u32, o: &mut Out<'_, F>) {
        let cfg = &self.cfg;
        self.scroll_sum = (self.scroll_sum.0.saturating_add(dx), self.scroll_sum.1.saturating_add(dy));
        let (sx, sy) = (abs(self.scroll_sum.0), abs(self.scroll_sum.1));
        if sy > sx.saturating_mul(2) && sx < AXIS_LOCK_COUNTS {
            dx = 0;
        } else if sx > sy.saturating_mul(2) && sy < AXIS_LOCK_COUNTS {
            dy = 0;
        }
        let sign = if cfg.natural_scroll { 1 } else { -1 };
        let scale = cfg.scroll_hi_res_scale;
        // Two fingers left pull the content left: a positive horizontal wheel.
        let raw = (
            self.scroll_acc.0.saturating_add((-dx * sign).saturating_mul(scale)),
            self.scroll_acc.1.saturating_add((dy * sign).saturating_mul(scale)),
        );
        let fine = (raw.0 / 16, raw.1 / 16);
        self.scroll_acc = (raw.0 % 16, raw.1 % 16);
        if fine != (0, 0) {
            // A touch that scrolled is no tap.
            if let Some(t) = &mut self.tap {
                t.moved = true;
            }
        }
        self.wheel(fine, o);
        // Frames come 8 ms or more apart; two at once (a coalesced report) are not a fling.
        let dt = now_ms.wrapping_sub(self.last_ms).clamp(8, 100) as i32;
        self.vel_q8 = (
            (self.vel_q8.0 + fine.0.saturating_mul(256) / dt) / 2,
            (self.vel_q8.1 + fine.1.saturating_mul(256) / dt) / 2,
        );
    }

    /// Hi-res units out, and whole notches as they accumulate.
    fn wheel<F: FnMut(VirtioInputEvent)>(&mut self, fine: (i32, i32), o: &mut Out<'_, F>) {
        if fine.1 != 0 {
            o.send(EV_REL, REL_WHEEL_HI_RES, fine.1);
            self.coarse_rem.1 = self.coarse_rem.1.saturating_add(fine.1);
            let notches = self.coarse_rem.1 / NOTCH;
            if notches != 0 {
                o.send(EV_REL, REL_WHEEL, notches);
                self.coarse_rem.1 -= notches * NOTCH;
            }
        }
        if fine.0 != 0 {
            o.send(EV_REL, REL_HWHEEL_HI_RES, fine.0);
            self.coarse_rem.0 = self.coarse_rem.0.saturating_add(fine.0);
            let notches = self.coarse_rem.0 / NOTCH;
            if notches != 0 {
                o.send(EV_REL, REL_HWHEEL, notches);
                self.coarse_rem.0 -= notches * NOTCH;
            }
        }
    }

    fn swipe<F: FnMut(VirtioInputEvent)>(&mut self, dx: i32, dy: i32, o: &mut Out<'_, F>) {
        let cfg = &self.cfg;
        self.swipe = (self.swipe.0.saturating_add(dx), self.swipe.1.saturating_add(dy));
        let (sx, sy) = (abs(self.swipe.0), abs(self.swipe.1));
        let threshold = cfg.swipe_threshold_counts;
        if self.swipe_fired || !cfg.three_finger_swipe || (sx < threshold && sy < threshold) {
            return;
        }
        self.swipe_fired = true;
        let chord = match (sx >= sy, self.swipe.0 < 0, self.swipe.1 < 0) {
            (true, true, _) => cfg.swipe_left_chord,
            (true, false, _) => cfg.swipe_right_chord,
            (false, _, true) => cfg.swipe_up_chord,
            (false, _, false) => cfg.swipe_down_chord,
        };
        if o.dirty {
            o.syn();
        }
        o.send(EV_KEY, chord[0], 1);
        o.send(EV_KEY, chord[1], 1);
        o.syn();
        o.send(EV_KEY, chord[1], 0);
        o.send(EV_KEY, chord[0], 0);
        o.syn();
    }

    fn stop_momentum(&mut self) {
        self.momentum = false;
        self.vel_q8 = (0, 0);
    }

    /// Timer tick (about every 8 ms) for two-finger scroll coasting after lift. Returns `true`
    /// while momentum is still active.
    pub fn tick_momentum(&mut self, dt_ms: u32, out: &mut impl FnMut(VirtioInputEvent)) -> bool {
        if !self.momentum {
            return false;
        }
        let mut o = Out { out, dirty: false };
        let dt = dt_ms.clamp(1, 100) as i32;
        let raw = (
            self.coast_acc.0.saturating_add(self.vel_q8.0.saturating_mul(dt)),
            self.coast_acc.1.saturating_add(self.vel_q8.1.saturating_mul(dt)),
        );
        let fine = (raw.0 / 256, raw.1 / 256);
        self.coast_acc = (raw.0 % 256, raw.1 % 256);
        self.wheel(fine, &mut o);
        let friction = self.cfg.momentum_friction_q8.clamp(1, 256);
        let decay = |v: i32| {
            let lost = (i64::from(v) * i64::from(friction) * i64::from(dt) / (256 * 8)) as i32;
            // Always lose at least one step, so coasting ends.
            v - if lost == 0 { v.signum() } else { lost }
        };
        self.vel_q8 = (decay(self.vel_q8.0), decay(self.vel_q8.1));
        if abs(self.vel_q8.0).max(abs(self.vel_q8.1)) < MOMENTUM_STOP_Q8 {
            self.stop_momentum();
        }
        o.finish();
        self.momentum
    }

    /// Releases any held physical button and resets every gesture (unplug or disconnect).
    pub fn release_all(&mut self, out: &mut impl FnMut(VirtioInputEvent)) {
        let mut o = Out { out, dirty: false };
        if let Some(btn) = self.held_btn.take() {
            o.send(EV_KEY, btn, 0);
        }
        *self = Self::new(self.cfg);
        o.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    /// A frame of touching fingers `(id, x, y, touch_major)`.
    fn frame(clicked: bool, fingers: &[(u8, i16, i16, u8)]) -> TouchFrame {
        let mut f = TouchFrame { clicked, count: fingers.len() as u8, ..TouchFrame::EMPTY };
        for (slot, &(id, x, y, major)) in f.contacts.iter_mut().zip(fingers) {
            *slot = TouchContact { id: id & 0x0F, x, y, touch_major: major, active: true };
        }
        f
    }

    fn ev(ty: u16, code: u16, value: i32) -> VirtioInputEvent {
        VirtioInputEvent::new(ty, code, value)
    }
    const SYN: VirtioInputEvent = VirtioInputEvent::new(EV_SYN, 0, 0);

    struct Rig {
        e: TouchpadGestureEngine,
        t: u32,
    }
    impl Rig {
        fn new(cfg: TouchpadConfig) -> Self {
            Self { e: TouchpadGestureEngine::new(cfg), t: 1000 }
        }
        fn step(&mut self, clicked: bool, fingers: &[(u8, i16, i16, u8)]) -> Vec<VirtioInputEvent> {
            self.t += 11;
            let mut out = Vec::new();
            self.e.process_frame(&frame(clicked, fingers), self.t, &mut |e| out.push(e));
            if !out.is_empty() {
                assert_eq!(out.last(), Some(&SYN), "non-empty frames end with SYN");
                assert_ne!(out.get(out.len().wrapping_sub(2)), Some(&SYN), "exactly one SYN at the end");
            }
            out
        }
        fn sum(events: &[VirtioInputEvent], code: u16) -> i32 {
            events.iter().filter(|e| e.event_type == EV_REL && e.code == code).map(|e| e.value).sum()
        }
    }

    #[test]
    fn touchpad_gesture_1f_accel_2f_hires_scroll_momentum_tap_rightclick_and_3f_swipe() {
        let d = TouchpadConfig::default();
        let mut r = Rig::new(d);

        // One finger, slow: 3 counts/frame at 0.5x is 27/256 px a frame; the 10th frame emits
        // the first pixel and keeps the remainder.
        assert_eq!(r.step(false, &[(1, 0, 0, 30)]), [], "landing finger does not move");
        for i in 1..=9 {
            assert_eq!(r.step(false, &[(1, 3 * i, 0, 30)]), [], "sub-pixel frame {i}");
        }
        assert_eq!(r.step(false, &[(1, 30, 0, 30)]), [ev(EV_REL, REL_X, 1), SYN]);
        assert_eq!(r.e.acc_q8, (270 - 256, 0));
        // The speed ramp: 24 counts is 1.0x, 120 counts 2.75x, faster is capped there.
        r.e.acc_q8 = (0, 0);
        assert_eq!(r.step(false, &[(1, 30, 24, 30)]), [ev(EV_REL, REL_Y, 1), SYN], "24*256/14 = 438");
        r.e.acc_q8 = (0, 0);
        assert_eq!(r.step(false, &[(1, 150, 24, 30)]), [ev(EV_REL, REL_X, 23), SYN], "120*704/14 = 6034");
        r.e.acc_q8 = (0, 0);
        assert_eq!(r.step(false, &[(1, -150, 24, 30)]), [ev(EV_REL, REL_X, -58), SYN], "-300*704/14 = -15085");
        assert_eq!(r.step(false, &[]), [], "a moving touch is no tap");

        // Two fingers down, natural: fingers down scroll up (+), 20 units per 10 counts, a whole
        // notch every 6 frames; the cross axis stays locked.
        r.step(false, &[(1, 0, 0, 30), (2, 500, 0, 30)]);
        let mut all = Vec::new();
        for i in 1..=6 {
            let out = r.step(false, &[(1, i, 10 * i, 30), (2, 500 - i, 10 * i, 30)]);
            assert!(out.iter().all(|e| e.code != REL_HWHEEL_HI_RES), "axis lock");
            all.extend(out);
        }
        assert_eq!(Rig::sum(&all, REL_WHEEL_HI_RES), 120);
        assert_eq!(Rig::sum(&all, REL_WHEEL), 1, "one notch");
        assert!(all.contains(&ev(EV_REL, REL_WHEEL, 1)) && all[all.len() - 2] == ev(EV_REL, REL_WHEEL, 1));
        // Lift: coasting continues in the same direction, slows, and ends.
        assert_eq!(r.step(false, &[]), [], "no tap after a scroll");
        assert!(r.e.momentum_active());
        let mut coast = Vec::new();
        let mut ticks = 0;
        while r.e.tick_momentum(8, &mut |e| coast.push(e)) {
            ticks += 1;
            assert!(ticks < 500, "momentum decays");
        }
        let hi: Vec<i32> = coast.iter().filter(|e| e.code == REL_WHEEL_HI_RES).map(|e| e.value).collect();
        assert!(hi.len() > 5 && hi.iter().all(|&v| v > 0), "coasts forward: {hi:?}");
        assert!(hi.first() >= hi.last(), "and slows");
        assert!(!r.e.tick_momentum(8, &mut |_| panic!("stopped")));
        // A new touch cancels coasting at once.
        r.step(false, &[(1, 0, 0, 30), (2, 500, 0, 30)]);
        for i in 1..=3 {
            r.step(false, &[(1, 0, 20 * i, 30), (2, 500, 20 * i, 30)]);
        }
        r.step(false, &[]);
        assert!(r.e.momentum_active());
        r.step(false, &[(3, 0, 0, 30)]);
        assert!(!r.e.momentum_active() && !r.e.tick_momentum(8, &mut |_| panic!("cancelled")));
        r.step(false, &[]); // a tap: discarded below by `release_all`
        // Classic direction, horizontal: fingers right scroll right (+) under classic.
        let mut classic = Rig::new(TouchpadConfig { natural_scroll: false, ..d });
        classic.step(false, &[(4, 0, 0, 30), (5, 0, 400, 30)]);
        let out = classic.step(false, &[(4, 10, 0, 30), (5, 10, 400, 30)]);
        assert_eq!(out, [ev(EV_REL, REL_HWHEEL_HI_RES, 20), SYN], "classic horizontal");
        let out = classic.step(false, &[(4, 10, 100, 30), (5, 10, 500, 30)]);
        assert_eq!(Rig::sum(&out, REL_WHEEL_HI_RES), -200, "classic vertical");
        let mut natural = Rig::new(d);
        natural.step(false, &[(4, 0, 0, 30), (5, 0, 400, 30)]);
        let out = natural.step(false, &[(4, 10, 0, 30), (5, 10, 400, 30)]);
        assert_eq!(out, [ev(EV_REL, REL_HWHEEL_HI_RES, -20), SYN], "natural horizontal");

        // Taps: one finger is a left click, two a right click; slow or clicked touches are not.
        let mut r = Rig::new(d);
        r.step(false, &[(1, 0, 0, 30)]);
        r.step(false, &[(1, 5, 5, 30)]);
        let left = [ev(EV_KEY, BTN_LEFT, 1), SYN, ev(EV_KEY, BTN_LEFT, 0), SYN];
        assert_eq!(r.step(false, &[]), left, "1-finger tap");
        r.step(false, &[(1, 0, 0, 30)]);
        r.step(false, &[(1, 0, 0, 30), (2, 300, 0, 30)]);
        r.step(false, &[(2, 300, 0, 30)]);
        let right = [ev(EV_KEY, BTN_RIGHT, 1), SYN, ev(EV_KEY, BTN_RIGHT, 0), SYN];
        assert_eq!(r.step(false, &[]), right, "2-finger tap, fingers lifting apart");
        r.step(false, &[(1, 0, 0, 30)]);
        r.t += 300;
        assert_eq!(r.step(false, &[]), [], "too slow for a tap");

        // Physical click with two fingers is a right click, released as such after one lifts.
        r.step(false, &[(1, 0, 0, 30), (2, 300, 0, 30)]);
        assert_eq!(r.step(true, &[(1, 0, 0, 30), (2, 300, 0, 30)]), [ev(EV_KEY, BTN_RIGHT, 1), SYN]);
        assert_eq!(r.step(true, &[(1, 0, 3, 30)]), [], "wobble inside the click deadzone");
        assert_eq!(r.step(false, &[(1, 0, 3, 30)]), [ev(EV_KEY, BTN_RIGHT, 0), SYN], "right, not left");
        assert_eq!(r.step(false, &[]), [], "a clicked touch is no tap");
        // One finger clicks left; release_all lets go of a held button.
        r.step(false, &[(1, 0, 0, 30)]);
        assert_eq!(r.step(true, &[(1, 0, 0, 30)]), [ev(EV_KEY, BTN_LEFT, 1), SYN]);
        let mut out = Vec::new();
        r.e.release_all(&mut |e| out.push(e));
        assert_eq!(out, [ev(EV_KEY, BTN_LEFT, 0), SYN], "release_all");
        out.clear();
        r.e.release_all(&mut |e| out.push(e));
        assert!(out.is_empty(), "nothing left held");
        assert_eq!(r.step(false, &[]), [], "release_all also ended the click");

        // Three-finger swipe: one chord per gesture, by dominant axis.
        let three = |x: i16, y: i16| [(1, x, y, 30), (2, x + 300, y, 30), (3, x + 600, y, 30)];
        r.step(false, &three(0, 0));
        assert_eq!(r.step(false, &three(-300, 20)), []);
        let chord = [ev(EV_KEY, 125, 1), ev(EV_KEY, 105, 1), SYN, ev(EV_KEY, 105, 0), ev(EV_KEY, 125, 0), SYN];
        assert_eq!(r.step(false, &three(-500, 40)), chord, "swipe left");
        assert_eq!(r.step(false, &three(-1500, 40)), [], "fires once");
        assert_eq!(r.step(false, &[]), [], "a swipe is no tap");
        r.step(false, &three(0, 0));
        let out = r.step(false, &three(10, -460));
        assert_eq!((out[1], out.len()), (ev(EV_KEY, 103, 1), 6), "swipe up");

        // Palm rejection: a wide contact neither moves, scrolls nor taps.
        let mut r = Rig::new(d);
        r.step(false, &[(7, 0, 0, 120)]);
        assert_eq!(r.step(false, &[(7, 400, 400, 120)]), []);
        assert_eq!(r.step(false, &[(7, 400, 400, 120), (1, 0, 0, 30)]), []);
        assert_eq!(r.step(false, &[(7, 800, 800, 120), (1, 30, 0, 30)]), [ev(EV_REL, REL_X, 2), SYN], "1 finger: 30*284/14");
        assert_eq!(r.e.last_frame().count, 2);
    }
}
