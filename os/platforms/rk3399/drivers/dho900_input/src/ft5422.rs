//! FocalTech FT5422 capacitive touch controller: I2C2 at 0x38, reset GPIO4_A7 (active low),
//! interrupt GPIO4_A6 (falling edge), 1024x600, up to 10 contacts.
//!
//! On every interrupt the driver reads the contact count and the first two contacts (six bytes
//! each: event flag and X, touch id and Y, weight, area) in one transfer, and the rest of the
//! frame only while more fingers are down. [`Tracker`] turns the frames into down / move / up
//! events per touch id, and [`to_virtio`] into evdev multi-touch (protocol B) events with
//! single-touch emulation.

use crate::{GpioBus, I2cBus, I2cError, Pin};
use makepad_os_core::drv::Clock;
use makepad_os_core::virtio::{VirtioInputEvent, EV_ABS, EV_KEY, EV_SYN};

pub const I2C_ADDR: u8 = 0x38;
pub const RESET: Pin = Pin::new(4, 'A', 7);
pub const IRQ: Pin = Pin::new(4, 'A', 6);
pub const WIDTH: u16 = 1024;
pub const HEIGHT: u16 = 600;
pub const MAX_POINTS: usize = 10;

pub mod reg {
    pub const DEVICE_MODE: u8 = 0x00;
    pub const TD_STATUS: u8 = 0x02;
    pub const P1_XH: u8 = 0x03;
    pub const ID_G_THGROUP: u8 = 0x80;
    pub const ID_G_PERIODACTIVE: u8 = 0x88;
    pub const ID_G_CIPHER: u8 = 0xa3;
    pub const ID_G_FIRMID: u8 = 0xa6;
    pub const ID_G_FOCALTECH_ID: u8 = 0xa8;
}

/// A whole frame: TD_STATUS at 0x02 through the tenth contact's last byte.
pub const FRAME_LEN: usize = 0x3f - 0x02 + 1;
/// The first read of each frame: TD_STATUS and two contacts, so one finger or a pinch costs one
/// short transfer.
pub const HEAD_LEN: usize = 1 + 6 * 2;
pub const RESET_HOLD_NS: u64 = 5_000_000;
pub const BOOT_WAIT_NS: u64 = 300_000_000;
pub const CHIP_FT5422: u8 = 0x54;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flag {
    Down,
    Up,
    Contact,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchPoint {
    pub id: u8,
    pub flag: Flag,
    pub x: u16,
    pub y: u16,
    pub weight: u8,
    pub area: u8,
}

/// Orientation and scale from the controller's coordinates to the screen's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transform {
    pub raw_w: u16,
    pub raw_h: u16,
    pub swap_xy: bool,
    pub invert_x: bool,
    pub invert_y: bool,
}

impl Transform {
    pub const IDENTITY: Self = Self { raw_w: WIDTH, raw_h: HEIGHT, swap_xy: false, invert_x: false, invert_y: false };

    pub fn apply(&self, x: u16, y: u16) -> (u16, u16) {
        let (x, y) = if self.swap_xy { (y, x) } else { (x, y) };
        let (rw, rh) = if self.swap_xy { (self.raw_h, self.raw_w) } else { (self.raw_w, self.raw_h) };
        let sx = (u32::from(x.min(rw - 1)) * u32::from(WIDTH) / u32::from(rw)) as u16;
        let sy = (u32::from(y.min(rh - 1)) * u32::from(HEIGHT) / u32::from(rh)) as u16;
        (if self.invert_x { WIDTH - 1 - sx } else { sx }, if self.invert_y { HEIGHT - 1 - sy } else { sy })
    }
}

/// Decodes one frame (from TD_STATUS on): up to `count` contacts with a valid id.
pub fn decode_frame(f: &[u8; FRAME_LEN], t: &Transform) -> heapless_points::Points {
    let mut out = heapless_points::Points::default();
    let count = usize::from(f[0] & 0x0f).min(MAX_POINTS);
    for i in 0..count {
        let p = &f[1 + 6 * i..1 + 6 * (i + 1)];
        let id = p[2] >> 4;
        if id >= MAX_POINTS as u8 {
            continue;
        }
        let flag = match p[0] >> 6 {
            0 => Flag::Down,
            1 => Flag::Up,
            2 => Flag::Contact,
            _ => Flag::None,
        };
        let (x, y) = t.apply(u16::from(p[0] & 0x0f) << 8 | u16::from(p[1]), u16::from(p[2] & 0x0f) << 8 | u16::from(p[3]));
        out.push(TouchPoint { id, flag, x, y, weight: p[4], area: p[5] >> 4 });
    }
    out
}

/// A fixed-capacity list of contacts (no allocation on the interrupt path).
pub mod heapless_points {
    use super::{TouchPoint, MAX_POINTS};

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Points {
        len: usize,
        items: [Option<TouchPoint>; MAX_POINTS],
    }

    impl Points {
        pub fn push(&mut self, p: TouchPoint) {
            if self.len < MAX_POINTS {
                self.items[self.len] = Some(p);
                self.len += 1;
            }
        }
        pub fn len(&self) -> usize {
            self.len
        }
        pub fn is_empty(&self) -> bool {
            self.len == 0
        }
        pub fn iter(&self) -> impl Iterator<Item = &TouchPoint> {
            self.items[..self.len].iter().flatten()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchEvent {
    Down { id: u8, x: u16, y: u16 },
    Move { id: u8, x: u16, y: u16 },
    Up { id: u8 },
}

/// Contact state per touch id; turns frames into events.
#[derive(Clone, Debug, Default)]
pub struct Tracker {
    active: [Option<(u16, u16)>; MAX_POINTS],
}

impl Tracker {
    pub fn update(&mut self, pts: &heapless_points::Points, out: &mut impl FnMut(TouchEvent)) {
        let mut seen = [false; MAX_POINTS];
        for p in pts.iter() {
            let id = p.id as usize;
            match p.flag {
                Flag::Up => {
                    if self.active[id].take().is_some() {
                        out(TouchEvent::Up { id: p.id });
                    }
                    seen[id] = true;
                }
                Flag::Down | Flag::Contact => {
                    seen[id] = true;
                    match self.active[id] {
                        None => out(TouchEvent::Down { id: p.id, x: p.x, y: p.y }),
                        Some(prev) if prev != (p.x, p.y) => out(TouchEvent::Move { id: p.id, x: p.x, y: p.y }),
                        Some(_) => {}
                    }
                    self.active[id] = Some((p.x, p.y));
                }
                Flag::None => {}
            }
        }
        // A contact the controller stopped reporting without a lift is lifted.
        for (id, a) in self.active.iter_mut().enumerate() {
            if a.is_some() && !seen[id] {
                *a = None;
                out(TouchEvent::Up { id: id as u8 });
            }
        }
    }

    pub fn contacts(&self) -> usize {
        self.active.iter().flatten().count()
    }

    /// The lowest-id contact, for single-touch emulation.
    pub fn first(&self) -> Option<(u16, u16)> {
        self.active.iter().flatten().next().copied()
    }
}

pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const ABS_MT_SLOT: u16 = 0x2f;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;
pub const BTN_TOUCH: u16 = 0x14a;
pub const SYN_REPORT: u16 = 0;

/// The evdev side: tracking ids and the touching state across frames.
#[derive(Clone, Debug, Default)]
pub struct VirtioTouch {
    next_tracking: i32,
    touching: bool,
}

/// One frame's events as evdev multi-touch (protocol B) plus BTN_TOUCH / ABS_X / ABS_Y of the
/// first contact, closed by SYN_REPORT. Nothing is sent for an empty frame.
pub fn to_virtio(vt: &mut VirtioTouch, tracker: &Tracker, events: &[TouchEvent], out: &mut impl FnMut(VirtioInputEvent)) {
    if events.is_empty() {
        return;
    }
    let abs = |code, v: i32| VirtioInputEvent::new(EV_ABS, code, v);
    for e in events {
        match *e {
            TouchEvent::Down { id, x, y } => {
                out(abs(ABS_MT_SLOT, i32::from(id)));
                out(abs(ABS_MT_TRACKING_ID, vt.next_tracking));
                vt.next_tracking = (vt.next_tracking + 1) & 0xffff;
                out(abs(ABS_MT_POSITION_X, i32::from(x)));
                out(abs(ABS_MT_POSITION_Y, i32::from(y)));
            }
            TouchEvent::Move { id, x, y } => {
                out(abs(ABS_MT_SLOT, i32::from(id)));
                out(abs(ABS_MT_POSITION_X, i32::from(x)));
                out(abs(ABS_MT_POSITION_Y, i32::from(y)));
            }
            TouchEvent::Up { id } => {
                out(abs(ABS_MT_SLOT, i32::from(id)));
                out(abs(ABS_MT_TRACKING_ID, -1));
            }
        }
    }
    let touching = tracker.contacts() > 0;
    if touching != vt.touching {
        out(VirtioInputEvent::new(EV_KEY, BTN_TOUCH, touching as i32));
        vt.touching = touching;
    }
    if let Some((x, y)) = tracker.first() {
        out(abs(ABS_X, i32::from(x)));
        out(abs(ABS_Y, i32::from(y)));
    }
    out(VirtioInputEvent::new(EV_SYN, SYN_REPORT, 0));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchInfo {
    pub chip_id: u8,
    pub firmware: u8,
    pub vendor: u8,
}

impl TouchInfo {
    pub fn is_ft5422(&self) -> bool {
        self.chip_id == CHIP_FT5422
    }
}

pub struct Ft5422<I: I2cBus> {
    pub i2c: I,
    pub transform: Transform,
    pub tracker: Tracker,
    pub virtio: VirtioTouch,
}

impl<I: I2cBus> Ft5422<I> {
    pub fn new(i2c: I, transform: Transform) -> Self {
        Self { i2c, transform, tracker: Tracker::default(), virtio: VirtioTouch::default() }
    }

    fn read_reg(&mut self, r: u8) -> Result<u8, I2cError> {
        let mut b = [0u8];
        self.i2c.write_read(I2C_ADDR, &[r], &mut b)?;
        Ok(b[0])
    }

    /// Reset pulse, controller boot time, then identification; leaves it in operating mode.
    pub fn reset_and_probe<G: GpioBus, C: Clock>(&mut self, gpio: &mut G, clock: &C) -> Result<TouchInfo, I2cError> {
        gpio.set(RESET, false);
        clock.wait(RESET_HOLD_NS);
        gpio.set(RESET, true);
        clock.wait(BOOT_WAIT_NS);
        self.i2c.write(I2C_ADDR, &[reg::DEVICE_MODE, 0])?;
        Ok(TouchInfo { chip_id: self.read_reg(reg::ID_G_CIPHER)?, firmware: self.read_reg(reg::ID_G_FIRMID)?, vendor: self.read_reg(reg::ID_G_FOCALTECH_ID)? })
    }

    /// The interrupt line is low while a frame waits.
    pub fn pending<G: GpioBus>(&self, gpio: &mut G) -> bool {
        !gpio.get(IRQ)
    }

    /// Interrupt handler: one frame read, typed events, then the matching evdev events.
    pub fn on_irq(&mut self, events: &mut impl FnMut(TouchEvent), virtio: &mut impl FnMut(VirtioInputEvent)) -> Result<usize, I2cError> {
        let mut f = [0u8; FRAME_LEN];
        self.i2c.write_read(I2C_ADDR, &[reg::TD_STATUS], &mut f[..HEAD_LEN])?;
        let count = usize::from(f[0] & 0x0f).min(MAX_POINTS);
        if count > 2 {
            self.i2c.write_read(I2C_ADDR, &[reg::TD_STATUS + HEAD_LEN as u8], &mut f[HEAD_LEN..1 + 6 * count])?;
        }
        let pts = decode_frame(&f, &self.transform);
        let mut list = [TouchEvent::Up { id: 0 }; 2 * MAX_POINTS];
        let mut n = 0;
        self.tracker.update(&pts, &mut |e| {
            if n < list.len() {
                list[n] = e;
                n += 1;
            }
        });
        for e in &list[..n] {
            events(*e);
        }
        to_virtio(&mut self.virtio, &self.tracker, &list[..n], virtio);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use alloc::vec::Vec;
    use core::cell::Cell;

    #[derive(Default)]
    struct Clk(Cell<u64>);
    impl Clock for Clk {
        fn now_ns(&self) -> u64 {
            self.0.get()
        }
        fn wait(&self, ns: u64) {
            self.0.set(self.0.get() + ns)
        }
    }

    /// The controller's register file; `frame` is what 0x02..0x3f read. `reads` logs each
    /// transfer's start register and length.
    struct Chip {
        regs: BTreeMap<u8, u8>,
        frame: [u8; FRAME_LEN],
        writes: Vec<Vec<u8>>,
        reads: Vec<(u8, usize)>,
    }

    impl Default for Chip {
        fn default() -> Self {
            Self { regs: BTreeMap::new(), frame: [0; FRAME_LEN], writes: Vec::new(), reads: Vec::new() }
        }
    }

    impl I2cBus for &mut Chip {
        fn write(&mut self, addr: u8, data: &[u8]) -> Result<(), I2cError> {
            if addr != I2C_ADDR {
                return Err(I2cError::Nack);
            }
            self.writes.push(data.to_vec());
            Ok(())
        }
        fn write_read(&mut self, addr: u8, wr: &[u8], rd: &mut [u8]) -> Result<(), I2cError> {
            if addr != I2C_ADDR {
                return Err(I2cError::Nack);
            }
            self.reads.push((wr[0], rd.len()));
            if (reg::TD_STATUS..reg::TD_STATUS + FRAME_LEN as u8).contains(&wr[0]) {
                let at = usize::from(wr[0] - reg::TD_STATUS);
                rd.copy_from_slice(&self.frame[at..at + rd.len()]);
            } else {
                rd[0] = self.regs.get(&wr[0]).copied().unwrap_or(0);
            }
            Ok(())
        }
    }

    #[derive(Default)]
    struct Gpio(Vec<(Pin, bool)>);
    impl GpioBus for Gpio {
        fn set(&mut self, pin: Pin, high: bool) {
            self.0.push((pin, high))
        }
        fn get(&mut self, _: Pin) -> bool {
            false
        }
    }

    fn point(flag: u8, id: u8, x: u16, y: u16) -> [u8; 6] {
        [flag << 6 | (x >> 8) as u8, x as u8, id << 4 | (y >> 8) as u8, y as u8, 0x20, 0x30]
    }

    fn frame(pts: &[[u8; 6]]) -> [u8; FRAME_LEN] {
        let mut f = [0xffu8; FRAME_LEN];
        f[0] = pts.len() as u8;
        for (i, p) in pts.iter().enumerate() {
            f[1 + 6 * i..7 + 6 * i].copy_from_slice(p);
        }
        f
    }

    #[test]
    fn frame_decoding_and_transform() {
        let f = frame(&[point(0, 0, 1023, 599), point(2, 3, 512, 300)]);
        let p = decode_frame(&f, &Transform::IDENTITY);
        let v: Vec<_> = p.iter().copied().collect();
        assert_eq!(v, vec![TouchPoint { id: 0, flag: Flag::Down, x: 1023, y: 599, weight: 0x20, area: 3 }, TouchPoint { id: 3, flag: Flag::Contact, x: 512, y: 300, weight: 0x20, area: 3 }]);
        let inv = Transform { invert_x: true, invert_y: true, ..Transform::IDENTITY };
        assert_eq!(inv.apply(0, 0), (1023, 599));
        let swapped = Transform { raw_w: 600, raw_h: 1024, swap_xy: true, ..Transform::IDENTITY };
        assert_eq!(swapped.apply(100, 900), (900, 100));
        assert_eq!(Transform::IDENTITY.apply(5000, 5000), (1023, 599), "clamped");
        let mut ten = frame(&[point(0, 15, 1, 1)]);
        ten[0] = 0x0f;
        assert!(decode_frame(&ten, &Transform::IDENTITY).is_empty(), "invalid ids and counts above 10 dropped");
        assert_eq!(FRAME_LEN, 62);
    }

    #[test]
    fn probe_then_two_finger_gesture_to_virtio() {
        let mut chip = Chip::default();
        chip.regs.insert(reg::ID_G_CIPHER, 0x54);
        chip.regs.insert(reg::ID_G_FIRMID, 0x0a);
        let mut gpio = Gpio::default();
        let clock = Clk::default();
        {
            let mut ts = Ft5422::new(&mut chip, Transform::IDENTITY);
            let info = ts.reset_and_probe(&mut gpio, &clock).unwrap();
            assert!(info.is_ft5422() && info.firmware == 0x0a);
        }
        assert_eq!(gpio.0, vec![(RESET, false), (RESET, true)]);
        assert_eq!(clock.now_ns(), RESET_HOLD_NS + BOOT_WAIT_NS);
        assert_eq!(chip.writes, vec![vec![0x00, 0x00]], "operating mode");

        let mut ts = Ft5422::new(&mut chip, Transform::IDENTITY);
        let run = |ts: &mut Ft5422<&mut Chip>, f: [u8; FRAME_LEN]| {
            ts.i2c.frame = f;
            let (mut ev, mut vi) = (Vec::new(), Vec::new());
            ts.on_irq(&mut |e| ev.push(e), &mut |e| vi.push(e)).unwrap();
            (ev, vi)
        };
        let (ev, vi) = run(&mut ts, frame(&[point(0, 0, 100, 200)]));
        assert_eq!(ev, vec![TouchEvent::Down { id: 0, x: 100, y: 200 }]);
        let abs = |c, v| VirtioInputEvent::new(EV_ABS, c, v);
        assert_eq!(
            vi,
            vec![abs(ABS_MT_SLOT, 0), abs(ABS_MT_TRACKING_ID, 0), abs(ABS_MT_POSITION_X, 100), abs(ABS_MT_POSITION_Y, 200), VirtioInputEvent::new(EV_KEY, BTN_TOUCH, 1), abs(ABS_X, 100), abs(ABS_Y, 200), VirtioInputEvent::new(EV_SYN, 0, 0)]
        );
        let (ev, _) = run(&mut ts, frame(&[point(2, 0, 110, 200), point(0, 1, 500, 500)]));
        assert_eq!(ev, vec![TouchEvent::Move { id: 0, x: 110, y: 200 }, TouchEvent::Down { id: 1, x: 500, y: 500 }]);
        let (ev, vi) = run(&mut ts, frame(&[point(2, 0, 110, 200), point(2, 1, 500, 500)]));
        assert!(ev.is_empty() && vi.is_empty(), "no change, no events");
        // Finger 0 lifts; finger 1 vanishes without a lift flag.
        let (ev, vi) = run(&mut ts, frame(&[point(1, 0, 110, 200)]));
        assert_eq!(ev, vec![TouchEvent::Up { id: 0 }, TouchEvent::Up { id: 1 }]);
        assert_eq!(&vi[vi.len() - 2..], &[VirtioInputEvent::new(EV_KEY, BTN_TOUCH, 0), VirtioInputEvent::new(EV_SYN, 0, 0)]);
        assert!(vi.contains(&abs(ABS_MT_TRACKING_ID, -1)));
        assert_eq!(ts.tracker.contacts(), 0);
    }

    /// One finger and a pinch cost one 13-byte transfer; more fingers read just their contacts
    /// on top, and every count decodes as the whole frame does.
    #[test]
    fn short_reads_decode_as_the_whole_frame() {
        for n in [0usize, 1, 2, 3, 5, MAX_POINTS] {
            let pts: Vec<[u8; 6]> = (0..n).map(|i| point(0, i as u8, 10 + 90 * i as u16, 20 + 50 * i as u16)).collect();
            let f = frame(&pts);
            let mut chip = Chip { frame: f, ..Chip::default() };
            let mut ts = Ft5422::new(&mut chip, Transform::IDENTITY);
            let mut ev = Vec::new();
            ts.on_irq(&mut |e| ev.push(e), &mut |_| {}).unwrap();
            let whole: Vec<TouchEvent> = decode_frame(&f, &Transform::IDENTITY).iter().map(|p| TouchEvent::Down { id: p.id, x: p.x, y: p.y }).collect();
            assert_eq!((ev.len(), &ev), (n, &whole), "{n} contacts");
            let mut reads = vec![(reg::TD_STATUS, HEAD_LEN)];
            if n > 2 {
                reads.push((reg::P1_XH + 12, 6 * (n - 2)));
            }
            assert_eq!(chip.reads, reads, "{n} contacts");
        }
    }
}
