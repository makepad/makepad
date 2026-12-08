//! HID input state is independent for each report ID. Only a complete report can replace it.
use crate::report_desc::{extract_bits, FieldKind, HidAppKind, HidField, HidReportMap};
use alloc::{vec, vec::Vec};
use makepad_os_core::{
    usb::{hid_usage_to_key, BTN_LEFT, REL_X, REL_Y},
    virtio::{VirtioInputEvent, EV_ABS, EV_KEY, EV_REL, EV_SYN},
};

const BTN_SOUTH: u16 = 0x130;
const BTN_TOUCH: u16 = 0x14a;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_TRACKING_ID: u16 = 0x39;
/// Consumer page (12) usages, and Apple's Fn key on its vendor pages, as evdev keys.
const MEDIA: [(u32, u16); 14] = [
    (0xc00e2, 113),
    (0xc00e9, 115),
    (0xc00ea, 114),
    (0xc00cd, 164),
    (0xc00b5, 163),
    (0xc00b6, 165),
    (0xc00b7, 166),
    (0xc006f, 225), // Brightness Up
    (0xc0070, 224), // Brightness Down
    (0xc00b8, 161), // Eject
    (0xc0221, 217), // AC Search
    (0xc0030, 142), // Apple's lock key: sleep, never power off
    (0xff0003, 0x1d0), // Apple Fn (vendor page 0x00FF)
    (0xff000003, 0x1d0), // Apple Fn (vendor page 0xFF00)
];
const HAT: [(i8, i8); 8] = [(0, -1), (1, -1), (1, 0), (1, 1), (0, 1), (-1, 1), (-1, 0), (-1, -1)];

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct HidGamepadSnapshot {
    pub x: i16,
    pub y: i16,
    pub rx: i16,
    pub ry: i16,
    pub z: u16,
    pub rz: u16,
    pub hat: (i8, i8),
    pub buttons: u16,
}

#[derive(Clone, Copy, Default)]
struct Held {
    keys: [u64; 4],
    consumer: u32,
    mouse: u8,
    buttons: u16,
}
impl Held {
    fn union(mut self, other: &Self) -> Self {
        for (a, b) in self.keys.iter_mut().zip(other.keys) {
            *a |= b;
        }
        self.consumer |= other.consumer;
        self.mouse |= other.mouse;
        self.buttons |= other.buttons;
        self
    }
    fn diff(self, next: Self, events: &mut Events<'_>) {
        for (i, (a, b)) in self.keys.into_iter().zip(next.keys).enumerate() {
            changed(a, b, |bit, on| {
                let usage = (i * 64 + usize::from(bit)) as u8;
                // Two physical backslash usages share one evdev key.
                if usage == 0x31 || usage == 0x32 {
                    return;
                }
                let code = hid_usage_to_key(usage);
                if code != 0 {
                    events.send(EV_KEY, code, on);
                }
            });
        }
        let backslashes = 3u64 << 0x31;
        let old = self.keys[0] & backslashes != 0;
        let new = next.keys[0] & backslashes != 0;
        if old != new {
            events.send(EV_KEY, hid_usage_to_key(0x31), new as i32);
        }
        changed(self.consumer.into(), next.consumer.into(), |i, v| events.send(EV_KEY, MEDIA[usize::from(i)].1, v));
        changed(self.mouse.into(), next.mouse.into(), |i, v| events.send(EV_KEY, BTN_LEFT + i, v));
        changed(self.buttons.into(), next.buttons.into(), |i, v| events.send(EV_KEY, BTN_SOUTH + i, v));
    }
}

fn changed(a: u64, b: u64, mut emit: impl FnMut(u16, i32)) {
    let mut diff = a ^ b;
    while diff != 0 {
        let bit = diff.trailing_zeros();
        emit(bit as u16, ((b >> bit) & 1) as i32);
        diff &= diff - 1;
    }
}

struct Events<'a> {
    emit: &'a mut dyn FnMut(VirtioInputEvent),
    dirty: bool,
}
impl Events<'_> {
    fn send(&mut self, ty: u16, code: u16, value: i32) {
        (self.emit)(VirtioInputEvent::new(ty, code, value));
        self.dirty = true;
    }
    fn finish(self) {
        if self.dirty {
            (self.emit)(VirtioInputEvent::new(EV_SYN, 0, 0));
        }
    }
}
fn scale(value: i32, field: &HidField, lo: i32, hi: i32) -> i32 {
    let min = i64::from(field.logical_min);
    let max = i64::from(field.logical_max);
    if max <= min {
        return lo;
    }
    lo + ((i64::from(value).clamp(min, max) - min) * i64::from(hi - lo) / (max - min)) as i32
}

#[derive(Clone, Copy, Default)]
struct Contact {
    id: Option<i32>,
    tip: bool,
    x: i32,
    y: i32,
}
struct Finger {
    report: u8,
    collection: u8,
    current: Contact,
}

#[derive(Default, Clone, Copy)]
struct Slot {
    previous: Contact,
    current: Contact,
}

struct TouchFrame {
    fingers: Vec<usize>,
    pending: Vec<Contact>,
    remaining: usize,
    slot_base: usize,
    capacity: usize,
}

impl TouchFrame {
    // Hybrid digitizers put the total Contact Count in the first report of a scan,
    // then send zero counts while filling the remaining contacts.
    fn apply(&mut self, count: Option<u8>, fingers: &[Finger], slots: &mut [Slot]) {
        if self.fingers.is_empty() {
            return;
        }
        if count != Some(0) || self.remaining == 0 {
            self.pending.clear();
            self.remaining = count.map_or(self.fingers.len(), usize::from);
        }
        let take = self.remaining.min(self.fingers.len());
        for &idx in &self.fingers[..take] {
            let contact = fingers[idx].current;
            if contact.tip && self.pending.len() < self.capacity {
                let id = contact.id.unwrap_or(idx as i32);
                if !self.pending.iter().any(|c| c.id == Some(id)) {
                    self.pending.push(Contact { id: Some(id), ..contact });
                }
            }
        }
        self.remaining -= take;
        if self.remaining != 0 {
            return;
        }
        let slots = &mut slots[self.slot_base..self.slot_base + self.capacity];
        for s in slots.iter_mut() {
            s.current.tip = false;
            if s.previous.tip {
                if let Some(i) = self.pending.iter().position(|c| c.id == s.previous.id) {
                    s.current = self.pending.swap_remove(i);
                }
            }
        }
        for (s, c) in slots.iter_mut().filter(|s| !s.current.tip).zip(self.pending.drain(..)) {
            s.current = c;
        }
    }
}

#[derive(Default, Clone, Copy)]
struct Wheel {
    multiplier: i32,
    remainder: i64,
    hi_rem: i64,
}
impl Wheel {
    fn send(&mut self, delta: i32, horizontal: bool, events: &mut Events<'_>) {
        let div = i64::from(self.multiplier.max(1));
        self.remainder += i64::from(delta);
        self.hi_rem += i64::from(delta) * 120;
        let coarse = self.remainder / div;
        let fine = self.hi_rem / div;
        self.remainder %= div;
        self.hi_rem %= div;
        if coarse != 0 {
            events.send(EV_REL, if horizontal { 6 } else { 8 }, coarse as i32);
        }
        if fine != 0 {
            events.send(EV_REL, if horizontal { 12 } else { 11 }, fine.clamp(i32::MIN.into(), i32::MAX.into()) as i32);
        }
    }
}

pub struct HidMapper {
    map: HidReportMap,
    reports: Vec<Held>,
    fingers: Vec<Finger>,
    finger_of: Vec<Option<usize>>,
    touch_frames: Vec<TouchFrame>,
    slots: Vec<Slot>,
    pad: HidGamepadSnapshot,
    wheels: [Wheel; 2],
}

impl HidMapper {
    pub fn new(map: HidReportMap) -> Self {
        let mut fingers: Vec<Finger> = Vec::new();
        let mut finger_of = Vec::with_capacity(map.fields.len());
        for f in &map.fields {
            let group = map.collections.get(usize::from(f.collection_idx)).filter(|c| {
                matches!(c.app, HidAppKind::Touchscreen | HidAppKind::Touchpad)
                    && f.kind == FieldKind::Input
                    && f.flags & 3 == 2
                    && (0..f.count).any(|j| {
                        matches!(map.usage(f, usize::from(j), true), Some(0xd0042 | 0xd0051 | 0x10030 | 0x10031))
                    })
            });
            let slot = group.map(|_| {
                let mut collection = f.collection_idx;
                // Bind fields to the enclosing Finger collection, including nested physical groups.
                while let Some(c) = map.collections.get(usize::from(collection)) {
                    if c.usage == 0x0d0022 || c.kind == 1 {
                        break;
                    }
                    match c.parent {
                        Some(p) => collection = p,
                        None => break,
                    }
                }
                fingers.iter().position(|v| v.collection == collection && v.report == f.report_id).unwrap_or_else(
                    || {
                        fingers.push(Finger { report: f.report_id, collection, current: Contact::default() });
                        fingers.len() - 1
                    },
                )
            });
            finger_of.push(slot);
        }
        let mut slot_count = 0;
        let touch_frames = map
            .layouts
            .iter()
            .map(|layout| {
                let groups: Vec<_> =
                    fingers.iter().enumerate().filter(|(_, f)| f.report == layout.id).map(|(i, _)| i).collect();
                let declared_count = map
                    .fields
                    .iter()
                    .filter(|f| f.report_id == layout.id && f.kind == FieldKind::Input && f.flags & 3 == 2)
                    .filter(|f| (0..f.count).any(|j| map.usage(f, usize::from(j), true) == Some(0xd0054)))
                    .map(|f| f.logical_max.clamp(0, 255) as usize)
                    .max()
                    .unwrap_or(0);
                let capacity = if groups.is_empty() { 0 } else { groups.len().max(declared_count) };
                let frame = TouchFrame {
                    fingers: groups,
                    pending: Vec::with_capacity(capacity),
                    remaining: 0,
                    slot_base: slot_count,
                    capacity,
                };
                slot_count += capacity;
                frame
            })
            .collect();
        Self {
            reports: vec![Held::default(); map.layouts.len()],
            map,
            fingers,
            finger_of,
            touch_frames,
            slots: vec![Slot::default(); slot_count],
            pad: HidGamepadSnapshot::default(),
            wheels: [Wheel::default(); 2],
        }
    }
    pub fn map(&self) -> &HidReportMap {
        &self.map
    }
    pub fn gamepad_snapshot(&self) -> HidGamepadSnapshot {
        self.pad
    }
    /// Set to the effective HID resolution multiplier negotiated for the corresponding wheel.
    pub fn set_wheel_multiplier(&mut self, horizontal: bool, multiplier: u16) {
        self.wheels[usize::from(horizontal)] = Wheel { multiplier: i32::from(multiplier.max(1)), ..Wheel::default() };
    }
    fn held(&self) -> Held {
        self.reports.iter().fold(Held::default(), Held::union)
    }

    pub fn report(&mut self, packet: &[u8], out: &mut impl FnMut(VirtioInputEvent)) -> bool {
        let (id, body) = if self.map.uses_report_ids {
            let Some((&id, body)) = packet.split_first() else {
                return false;
            };
            (id, body)
        } else {
            (0, packet)
        };
        let Some(idx) = self.map.layouts.iter().position(|r| r.id == id) else {
            return false;
        };
        let bits = self.map.layouts[idx].bits[FieldKind::Input as usize];
        if bits == 0 || body.len() < usize::from(bits.div_ceil(8)) {
            return false;
        }
        let old = self.held();
        let old_pad = self.pad;
        let mut next = Held::default();
        let mut rollover = false;
        let mut contact_count = None;
        let mut events = Events { emit: out, dirty: false };
        for (n, f) in self.map.fields.iter().enumerate() {
            if f.kind != FieldKind::Input || f.report_id != id || f.flags & 1 != 0 {
                continue;
            }
            let app = self.map.collections.get(usize::from(f.collection_idx)).map_or(self.map.app_kind, |c| c.app);
            for j in 0..f.count {
                let offset = f.bit_offset + j * u16::from(f.bit_size);
                let Some(v) = extract_bits(body, offset, f.bit_size, f.logical_min < 0) else {
                    return false;
                };
                let variable = f.flags & 2 != 0;
                let index = if variable {
                    usize::from(j)
                } else {
                    if v < f.logical_min || v > f.logical_max {
                        continue;
                    }
                    (i64::from(v) - i64::from(f.logical_min)) as usize
                };
                let Some(usage) = self.map.usage(f, index, variable) else { continue };
                let active = !variable || v != 0;
                match (usage >> 16, usage as u16) {
                    (7, 1..=3) if !variable => rollover = true,
                    (7, key @ 4..=255) if active => next.keys[usize::from(key / 64)] |= 1u64 << (key % 64),
                    (12, 0x238) => self.wheels[1].send(v, true, &mut events),
                    (12 | 0xff | 0xff00, _) if active => {
                        if let Some(i) = MEDIA.iter().position(|(u, _)| *u == usage) {
                            next.consumer |= 1 << i;
                        }
                    }
                    (9, key @ 1..=16) if active && matches!(app, HidAppKind::Gamepad | HidAppKind::Joystick) => {
                        next.buttons |= 1 << (key - 1)
                    }
                    (9, key @ 1..=8) if active => next.mouse |= 1 << (key - 1),
                    (1, 0x38) => self.wheels[0].send(v, false, &mut events),
                    (1, 0x30 | 0x31) if f.flags & 4 != 0 && v != 0 => {
                        events.send(EV_REL, if usage as u16 == 0x30 { REL_X } else { REL_Y }, v)
                    }
                    (13, 0x54) => contact_count = u8::try_from(v).ok(),
                    (page, code) if matches!(app, HidAppKind::Touchscreen | HidAppKind::Touchpad) => {
                        if let Some(i) = self.finger_of[n] {
                            let t = &mut self.fingers[i].current;
                            match (page, code) {
                                (13, 0x42) => t.tip = active,
                                (13, 0x51) => t.id = Some(v),
                                (1, 0x30) => t.x = scale(v, f, 0, 32767),
                                (1, 0x31) => t.y = scale(v, f, 0, 32767),
                                _ => {}
                            }
                        }
                    }
                    (page, code) if matches!(app, HidAppKind::Gamepad | HidAppKind::Joystick) => match (page, code) {
                        (1, 0x30) => self.pad.x = scale(v, f, -32768, 32767) as i16,
                        (1, 0x31) => self.pad.y = scale(v, f, -32768, 32767) as i16,
                        (1, 0x33) => self.pad.rx = scale(v, f, -32768, 32767) as i16,
                        (1, 0x34) => self.pad.ry = scale(v, f, -32768, 32767) as i16,
                        (1, 0x32) | (2, 0xc4) => self.pad.z = scale(v, f, 0, 32767) as u16,
                        (1, 0x35) | (2, 0xc5) => self.pad.rz = scale(v, f, 0, 32767) as u16,
                        (1, 0x39) => {
                            self.pad.hat = if v < f.logical_min || v > f.logical_max {
                                (0, 0)
                            } else {
                                let direction = (i64::from(v) - i64::from(f.logical_min)) * 8
                                    / (i64::from(f.logical_max) - i64::from(f.logical_min) + 1);
                                HAT[direction as usize]
                            }
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
        }
        if rollover {
            next.keys = self.reports[idx].keys;
        }
        self.reports[idx] = next;
        let held = self.held();
        old.diff(held, &mut events);
        self.pad.buttons = held.buttons;
        pad_diff(old_pad, self.pad, &mut events);
        self.touch_frames[idx].apply(contact_count, &self.fingers, &mut self.slots);
        touch_diff(&mut self.slots, &mut events);
        events.finish();
        true
    }

    pub fn release_all(&mut self, out: &mut impl FnMut(VirtioInputEvent)) {
        let mut events = Events { emit: out, dirty: false };
        self.held().diff(Held::default(), &mut events);
        self.reports.fill(Held::default());
        pad_diff(self.pad, HidGamepadSnapshot::default(), &mut events);
        self.pad = HidGamepadSnapshot::default();
        for f in &mut self.fingers {
            f.current = Contact::default();
        }
        for frame in &mut self.touch_frames {
            frame.pending.clear();
            frame.remaining = 0;
        }
        for slot in &mut self.slots {
            slot.current = Contact::default();
        }
        touch_diff(&mut self.slots, &mut events);
        events.finish();
    }

    pub fn led_report_id(&self) -> Option<u8> {
        self.map
            .fields
            .iter()
            .find(|f| {
                f.kind == FieldKind::Output
                    && f.flags & 3 == 2
                    && (0..f.count).any(|j| matches!(self.map.usage(f, usize::from(j), true), Some(0x80001..=0x80003)))
            })
            .map(|f| f.report_id)
    }

    pub fn build_kbd_led_report(&self, num: bool, caps: bool, scroll: bool, dst: &mut [u8]) -> usize {
        let Some(id) = self.led_report_id() else {
            return 0;
        };
        let Some(layout) = self.map.layouts.iter().find(|r| r.id == id) else {
            return 0;
        };
        let prefix = usize::from(self.map.uses_report_ids);
        let len = prefix + usize::from(layout.bits[FieldKind::Output as usize].div_ceil(8));
        let Some(report) = dst.get_mut(..len) else {
            return 0;
        };
        report.fill(0);
        if prefix != 0 {
            report[0] = id;
        }
        for f in &self.map.fields {
            if f.kind != FieldKind::Output || f.flags & 3 != 2 || f.report_id != id {
                continue;
            }
            for j in 0..f.count {
                let set = match self.map.usage(f, usize::from(j), true) {
                    Some(0x80001) => num,
                    Some(0x80002) => caps,
                    Some(0x80003) => scroll,
                    _ => false,
                };
                if set {
                    let bit = f.bit_offset + j * u16::from(f.bit_size);
                    report[prefix + usize::from(bit / 8)] |= 1 << (bit % 8);
                }
            }
        }
        len
    }
}

fn pad_diff(old: HidGamepadSnapshot, new: HidGamepadSnapshot, events: &mut Events<'_>) {
    fn axes(p: HidGamepadSnapshot) -> [i32; 8] {
        [p.x.into(), p.y.into(), p.z.into(), p.rx.into(), p.ry.into(), p.rz.into(), p.hat.0.into(), p.hat.1.into()]
    }
    for ((a, b), code) in axes(old).into_iter().zip(axes(new)).zip([0, 1, 2, 3, 4, 5, 16, 17]) {
        if a != b {
            events.send(EV_ABS, code, b);
        }
    }
}

fn touch_diff(fingers: &mut [Slot], events: &mut Events<'_>) {
    let primary_before = fingers.iter().position(|f| f.previous.tip);
    let primary = fingers.iter().position(|f| f.current.tip);
    if primary_before.is_some() != primary.is_some() {
        events.send(EV_KEY, BTN_TOUCH, primary.is_some() as i32);
    }
    for (i, f) in fingers.iter_mut().enumerate() {
        let t = f.current;
        let p = f.previous;
        let new = t.tip && (!p.tip || t.id != p.id);
        let lift = p.tip && (!t.tip || t.id != p.id);
        if new || lift || (t.tip && (t.x != p.x || t.y != p.y)) {
            events.send(EV_ABS, ABS_MT_SLOT, i as i32);
            if lift {
                events.send(EV_ABS, ABS_MT_TRACKING_ID, -1);
            }
            if new {
                events.send(EV_ABS, ABS_MT_TRACKING_ID, t.id.unwrap_or(i as i32));
            }
            if t.tip && (new || p.x != t.x) {
                events.send(EV_ABS, 0x35, t.x);
            }
            if t.tip && (new || p.y != t.y) {
                events.send(EV_ABS, 0x36, t.y);
            }
        }
        if primary == Some(i) {
            if new || primary != primary_before || t.x != p.x {
                events.send(EV_ABS, 0, t.x);
            }
            if new || primary != primary_before || t.y != p.y {
                events.send(EV_ABS, 1, t.y);
            }
        }
        f.previous = t;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        report_desc::parse_report_descriptor,
        tests::{touch, MEDIA as CONSUMER, MOUSE, NKRO, PAD},
    };
    fn mapper(desc: &[u8]) -> HidMapper {
        HidMapper::new(parse_report_descriptor(desc).unwrap())
    }
    fn feed(m: &mut HidMapper, r: &[u8]) -> Vec<VirtioInputEvent> {
        let mut out = vec![];
        assert!(m.report(r, &mut |e| out.push(e)));
        out
    }
    fn unplug(m: &mut HidMapper) -> Vec<VirtioInputEvent> {
        let mut out = vec![];
        m.release_all(&mut |e| out.push(e));
        m.release_all(&mut |_| panic!("repeat release"));
        out
    }
    #[test]
    fn hid_mapper_nkro_10_keys_wheel_hires_touch_scale_gamepad_hat_and_unplug_release() {
        let key = |code, v| VirtioInputEvent::new(EV_KEY, code, v);
        let rel = |code, v| VirtioInputEvent::new(EV_REL, code, v);
        let abs = |code, v| VirtioInputEvent::new(EV_ABS, code, v);
        let mut m = mapper(NKRO);
        let mut report = [0; 31];
        report[0] = 1;
        for usage in 4..14 {
            report[2 + usage / 8] |= 1 << (usage % 8);
        }
        let down = feed(&mut m, &report);
        assert_eq!(down.len(), 11);
        assert!(feed(&mut m, &report).is_empty());
        assert!(!m.report(&report[..30], &mut |_| panic!("truncation changed state")));
        let up = unplug(&mut m);
        assert_eq!(up.len(), 11);
        for usage in 4..14 {
            let code = hid_usage_to_key(usage);
            assert!(down.contains(&key(code, 1)) && up.contains(&key(code, 0)));
        }

        // Separate report IDs feeding the same key cannot prematurely release each other.
        let mut multi = NKRO[..NKRO.len() - 1].to_vec();
        multi.extend([0x85, 3, 5, 7, 0x19, 0, 0x29, 127, 0x15, 0, 0x25, 127, 0x75, 8, 0x95, 10, 0x81, 0, 0xc0]);
        let mut m = mapper(&multi);
        feed(&mut m, &report);
        assert!(feed(&mut m, &[3, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_empty());
        assert!(feed(&mut m, &[3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1]).is_empty());
        report[2..].fill(0);
        assert!(!feed(&mut m, &report).contains(&key(30, 0)));
        assert!(unplug(&mut m).contains(&key(30, 0)));

        let mut m = mapper(MOUSE);
        let events = feed(&mut m, &[17, 0xfe, 255, 1, 1, 255, 2]);
        for e in [
            key(BTN_LEFT, 1),
            key(BTN_LEFT + 4, 1),
            rel(0, -2),
            rel(1, 257),
            rel(8, -1),
            rel(11, -120),
            rel(6, 2),
            rel(12, 240),
        ] {
            assert!(events.contains(&e));
        }
        m.set_wheel_multiplier(false, 4);
        for tick in 1..=4 {
            let e = feed(&mut m, &[17, 0, 0, 0, 0, 1, 0]);
            assert!(e.contains(&rel(11, 30)));
            assert_eq!(e.contains(&rel(8, 1)), tick == 4);
        }
        let up = unplug(&mut m);
        assert!(up.contains(&key(BTN_LEFT, 0)) && up.contains(&key(BTN_LEFT + 4, 0)));

        let mut m = mapper(&touch());
        let points = [7, 1, 12, 0, 0, 255, 15, 1, 42, 255, 15, 0, 0];
        let e = feed(&mut m, &points);
        for v in [
            key(BTN_TOUCH, 1),
            abs(ABS_MT_TRACKING_ID, 12),
            abs(ABS_MT_TRACKING_ID, 42),
            abs(0, 0),
            abs(1, 32767),
            abs(0x35, 32767),
            abs(0x36, 0),
        ] {
            assert!(e.contains(&v));
        }
        assert!(feed(&mut m, &points).is_empty());
        let mut reordered = vec![7];
        reordered.extend_from_slice(&points[7..]);
        reordered.extend_from_slice(&points[1..7]);
        assert!(feed(&mut m, &reordered).is_empty(), "stable contact slots when wire order changes");
        let up = unplug(&mut m);
        assert_eq!(up.iter().filter(|v| **v == abs(ABS_MT_TRACKING_ID, -1)).count(), 2);
        assert!(up.contains(&key(BTN_TOUCH, 0)));

        let mut serial = touch();
        // Keep one Finger collection and append the digitizer Contact Count.
        let end = serial.iter().position(|&b| b == 0xc0).unwrap() + 1;
        serial.truncate(end);
        serial.extend([5, 13, 9, 0x54, 0x15, 0, 0x25, 10, 0x75, 8, 0x95, 1, 0x81, 2, 0xc0]);
        let mut m = mapper(&serial);
        assert!(feed(&mut m, &[7, 1, 12, 0, 0, 0, 0, 2]).is_empty(), "partial scan");
        let e = feed(&mut m, &[7, 1, 42, 255, 15, 0, 0, 0]);
        assert!(e.contains(&abs(ABS_MT_TRACKING_ID, 12)) && e.contains(&abs(ABS_MT_TRACKING_ID, 42)));
        let e = feed(&mut m, &[7, 1, 42, 255, 15, 0, 0, 1]);
        assert!(e.contains(&abs(ABS_MT_TRACKING_ID, -1)) && !e.contains(&key(BTN_TOUCH, 0)));
        assert!(unplug(&mut m).contains(&key(BTN_TOUCH, 0)));

        let mut m = mapper(PAD);
        for (hat, expected) in HAT.iter().copied().chain([(0, 0)]).enumerate() {
            feed(&mut m, &[0, 255, 255, 0, 255, 0, hat as u8 | 16, 0x80]);
            let p = m.gamepad_snapshot();
            assert_eq!(p.hat, expected);
            assert_eq!((p.x, p.y, p.rx, p.ry, p.z, p.rz, p.buttons), (-32768, 32767, 32767, -32768, 32767, 0, 0x801));
        }
        let e = unplug(&mut m);
        assert!(e.contains(&key(BTN_SOUTH, 0)) && e.contains(&key(BTN_SOUTH + 11, 0)));
        let mut m = mapper(CONSUMER);
        let down = feed(&mut m, &[127]);
        let up = unplug(&mut m);
        for (_, code) in &MEDIA[..7] {
            assert!(down.contains(&key(*code, 1)) && up.contains(&key(*code, 0)));
        }
        // Apple keyboards: brightness, eject, search and lock, and Fn on the vendor page.
        #[rustfmt::skip]
        let apple = [5, 12, 9, 1, 0xa1, 1, 0x15, 0, 0x25, 1, 9, 0x6f, 9, 0x70, 9, 0xb8, 0x0a, 0x21, 2, 9, 0x30,
            0x75, 1, 0x95, 5, 0x81, 2, 5, 0xff, 9, 3, 0x95, 1, 0x81, 2, 0x95, 2, 0x81, 1, 0xc0];
        let mut m = mapper(&apple);
        let down = feed(&mut m, &[0x3f]);
        let up = unplug(&mut m);
        for code in [225, 224, 161, 217, 142, 0x1d0] {
            assert!(down.contains(&key(code, 1)) && up.contains(&key(code, 0)), "apple key {code}");
        }
    }
}
