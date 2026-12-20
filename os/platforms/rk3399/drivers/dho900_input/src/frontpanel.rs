//! The front-panel MCU on UART0 (1 500 000 baud, 8N1): keys and knobs in, LEDs and power
//! commands out.
//!
//! Every frame, both ways, is `FA cmd data crc AF`, where crc is CRC-7/MMC over `cmd, data`.
//! A key sends its code as the data byte on press and data 0 on release; a knob sends one frame
//! per detent (clockwise / counter-clockwise codes) and a press code. `cmd` is ignored except
//! that `cmd 6` with any of `data & 0x70` belongs to a motor other models have.
//!
//! The power key needs an answer: the MCU powers the unit down unless the host sends "cancel
//! power-down" right after the key, so [`FrontPanel`] answers it by itself unless told not to.

use crate::UartBus;
use makepad_os_core::drv::Clock;
use makepad_os_core::virtio::{VirtioInputEvent, EV_KEY, EV_SYN};

pub const HEAD: u8 = 0xfa;
pub const TAIL: u8 = 0xaf;
pub const BAUD: u32 = 1_500_000;

/// CRC-7/MMC (poly 0x09, init 0, MSB first) over the command and data bytes.
pub const fn crc7(cmd: u8, data: u8) -> u8 {
    let bytes = [cmd, data];
    let mut c: u8 = 0;
    let mut i = 0;
    while i < 2 {
        c ^= bytes[i];
        let mut k = 0;
        while k < 8 {
            c = if c & 0x80 != 0 { (c << 1) ^ 0x12 } else { c << 1 };
            k += 1;
        }
        i += 1;
    }
    (c & 0xfe) >> 1
}

pub const fn frame(cmd: u8, data: u8) -> [u8; 5] {
    [HEAD, cmd, data, crc7(cmd, data), TAIL]
}

/// Host to MCU commands.
pub mod cmd {
    pub const LEDS_0_7: u8 = 1;
    pub const LEDS_8_15: u8 = 2;
    pub const LEDS_16_18: u8 = 3;
    pub const POWER_LED_FLASH: u8 = 4;
    pub const POWER: u8 = 5;
    pub const VERSION: u8 = 6;
    pub const POWER_ON_MODE: u8 = 0xff;
    /// `cmd 5` data values.
    pub const UI_LOADED: u8 = 0;
    pub const POWER_OFF: u8 = 1;
    pub const CANCEL_POWER_DOWN: u8 = 2;
    pub const RESTART: u8 = 3;
    pub const VERSION_QUERY: u8 = 0xbb;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    Ref = 0x01,
    La = 0x02,
    Gi = 0x03,
    HorizontalMenu = 0x04,
    Navigate = 0x05,
    NavForward = 0x06,
    NavPlay = 0x07,
    NavBack = 0x08,
    TriggerSlope = 0x09,
    TriggerForce = 0x0a,
    Clear = 0x0b,
    RunStop = 0x0c,
    Auto = 0x0d,
    Single = 0x0e,
    Measure = 0x0f,
    Cursor = 0x10,
    Default = 0x11,
    Analyse = 0x12,
    TouchLock = 0x13,
    Quick = 0x14,
    Ch1 = 0x15,
    Ch2 = 0x16,
    Ch3 = 0x17,
    Ch4 = 0x18,
    Math = 0x19,
    TriggerMenu = 0x1a,
    Power = 0x1b,
}

impl Key {
    pub const ALL: [Key; 27] = [
        Key::Ref, Key::La, Key::Gi, Key::HorizontalMenu, Key::Navigate, Key::NavForward, Key::NavPlay, Key::NavBack, Key::TriggerSlope, Key::TriggerForce, Key::Clear, Key::RunStop, Key::Auto, Key::Single,
        Key::Measure, Key::Cursor, Key::Default, Key::Analyse, Key::TouchLock, Key::Quick, Key::Ch1, Key::Ch2, Key::Ch3, Key::Ch4, Key::Math, Key::TriggerMenu, Key::Power,
    ];

    pub fn from_code(c: u8) -> Option<Key> {
        Key::ALL.get(usize::from(c).wrapping_sub(1)).copied()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Knob {
    HorizontalPosition = 0,
    VerticalPosition,
    Multipurpose2,
    Multipurpose1,
    HorizontalScale,
    VerticalScale,
    TriggerLevel,
}

impl Knob {
    pub const ALL: [Knob; 7] = [Knob::HorizontalPosition, Knob::VerticalPosition, Knob::Multipurpose2, Knob::Multipurpose1, Knob::HorizontalScale, Knob::VerticalScale, Knob::TriggerLevel];

    /// Knob codes are `0x8a + 0x10 * knob` (+0 clockwise, +1 counter-clockwise, +2 pressed).
    pub const fn base(self) -> u8 {
        0x8a + 0x10 * self as u8
    }

    fn from_code(c: u8) -> Option<(Knob, u8)> {
        if !(0x8a..=0xec).contains(&c) {
            return None;
        }
        let k = (c - 0x8a) >> 4;
        let sub = (c - 0x8a) & 0xf;
        (sub <= 2).then(|| (Knob::ALL[usize::from(k)], sub))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelEvent {
    Key { key: Key, down: bool },
    /// One detent: +1 clockwise, -1 counter-clockwise.
    Turn { knob: Knob, dir: i8 },
    Push { knob: Knob, down: bool },
    /// A valid frame with a code this driver does not know.
    Unknown { cmd: u8, data: u8 },
}

/// The LED bitmask (hardware bits 0..18).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Leds(pub u32);

impl Leds {
    pub const TOUCH: u32 = 1 << 0;
    pub const LA: u32 = 1 << 1;
    pub const GI: u32 = 1 << 2;
    pub const B_UP_DOWN: u32 = 1 << 3;
    pub const INTENSITY: u32 = 1 << 4;
    pub const B_LEFT_RIGHT: u32 = 1 << 5;
    pub const A_LEFT_RIGHT: u32 = 1 << 6;
    pub const A_UP_DOWN: u32 = 1 << 7;
    pub const SLOPE2: u32 = 1 << 8;
    pub const SLOPE1: u32 = 1 << 9;
    pub const CH: [u32; 4] = [1 << 10, 1 << 11, 1 << 12, 1 << 13];
    pub const SINGLE_ORANGE: u32 = 1 << 14;
    pub const SINGLE_RED: u32 = 1 << 15;
    pub const RUN: u32 = 1 << 16;
    pub const STOP: u32 = 1 << 17;
    pub const ALL: u32 = 0x7_ffff;
    const RUN_STATE: u32 = Self::RUN | Self::STOP | Self::SINGLE_RED | Self::SINGLE_ORANGE;

    /// The three LED frames (`cmd 1, 2, 3`).
    pub fn frames(self) -> [[u8; 5]; 3] {
        [frame(cmd::LEDS_0_7, self.0 as u8), frame(cmd::LEDS_8_15, (self.0 >> 8) as u8), frame(cmd::LEDS_16_18, (self.0 >> 16) as u8 & 0x7)]
    }

    pub fn set(&mut self, bits: u32, on: bool) {
        if on {
            self.0 |= bits
        } else {
            self.0 &= !bits
        }
    }

    /// RUN, STOP and both SINGLE LEDs are one state.
    pub fn set_run_state(&mut self, s: RunLed) {
        self.0 &= !Self::RUN_STATE;
        self.0 |= match s {
            RunLed::Off => 0,
            RunLed::Run => Self::RUN,
            RunLed::Stop => Self::STOP,
            RunLed::SingleArmed => Self::SINGLE_ORANGE,
            RunLed::SingleWaiting => Self::SINGLE_RED,
        };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunLed {
    Off,
    Run,
    Stop,
    SingleArmed,
    SingleWaiting,
}

/// Frame parser: resynchronises on HEAD, checks TAIL and CRC.
#[derive(Clone, Debug, Default)]
pub struct Parser {
    buf: [u8; 5],
    n: usize,
    pub bad_frames: u32,
}

impl Parser {
    /// Feeds one byte; returns `(cmd, data)` when a valid frame completes.
    pub fn push(&mut self, b: u8) -> Option<(u8, u8)> {
        if self.n == 0 && b != HEAD {
            return None;
        }
        self.buf[self.n] = b;
        self.n += 1;
        if self.n < 5 {
            return None;
        }
        self.n = 0;
        let [_, c, d, crc, tail] = self.buf;
        if tail == TAIL && crc == crc7(c, d) {
            return Some((c, d));
        }
        self.bad_frames = self.bad_frames.saturating_add(1);
        // Resynchronise: a HEAD inside the rejected frame may start the real one.
        if let Some(p) = self.buf[1..].iter().position(|&x| x == HEAD) {
            let rest: [u8; 4] = [self.buf[1], self.buf[2], self.buf[3], self.buf[4]];
            for &x in &rest[p..] {
                if let Some(f) = self.push(x) {
                    return Some(f);
                }
            }
        }
        None
    }
}

/// Decoder state: which key or knob a release (data 0) belongs to.
#[derive(Clone, Debug, Default)]
pub struct Decoder {
    held: Option<u8>,
}

impl Decoder {
    pub fn decode(&mut self, c: u8, d: u8) -> Option<PanelEvent> {
        if c == cmd::VERSION && d & 0x70 != 0 {
            return None; // motor frames of other models
        }
        if d == 0 {
            return match self.held.take() {
                Some(code) => match (Key::from_code(code), Knob::from_code(code)) {
                    (Some(key), _) => Some(PanelEvent::Key { key, down: false }),
                    (None, Some((knob, 2))) => Some(PanelEvent::Push { knob, down: false }),
                    _ => None,
                },
                None => None,
            };
        }
        if let Some(key) = Key::from_code(d) {
            self.held = Some(d);
            return Some(PanelEvent::Key { key, down: true });
        }
        match Knob::from_code(d) {
            Some((knob, 0)) => Some(PanelEvent::Turn { knob, dir: 1 }),
            Some((knob, 1)) => Some(PanelEvent::Turn { knob, dir: -1 }),
            Some((knob, _)) => {
                self.held = Some(d);
                Some(PanelEvent::Push { knob, down: true })
            }
            None => Some(PanelEvent::Unknown { cmd: c, data: d }),
        }
    }
}

/// The evdev key codes the panel reports, in the key space above BTN_TRIGGER_HAPPY1 (0x2c0):
/// keys at 0x2c0 + code - 1, knob turns and pushes after them. The power key is KEY_POWER.
pub const KEY_POWER: u16 = 116;
pub const PANEL_KEY_BASE: u16 = 0x2c0;
pub const KNOB_KEY_BASE: u16 = PANEL_KEY_BASE + 27;

pub fn evdev_code(e: &PanelEvent) -> Option<u16> {
    match *e {
        PanelEvent::Key { key: Key::Power, .. } => Some(KEY_POWER),
        PanelEvent::Key { key, .. } => Some(PANEL_KEY_BASE + key as u16 - 1),
        PanelEvent::Turn { knob, dir } => Some(KNOB_KEY_BASE + 3 * knob as u16 + if dir > 0 { 0 } else { 1 }),
        PanelEvent::Push { knob, .. } => Some(KNOB_KEY_BASE + 3 * knob as u16 + 2),
        PanelEvent::Unknown { .. } => None,
    }
}

/// A panel event as evdev events: keys and pushes as press or release, a knob detent as a
/// press-release pair; each closed by SYN_REPORT.
pub fn to_virtio(e: &PanelEvent, out: &mut impl FnMut(VirtioInputEvent)) {
    let Some(code) = evdev_code(e) else { return };
    let key = |v: i32| VirtioInputEvent::new(EV_KEY, code, v);
    match *e {
        PanelEvent::Turn { .. } => {
            out(key(1));
            out(key(0));
        }
        PanelEvent::Key { down, .. } | PanelEvent::Push { down, .. } => out(key(down as i32)),
        PanelEvent::Unknown { .. } => return,
    }
    out(VirtioInputEvent::new(EV_SYN, 0, 0));
}

pub struct FrontPanel<U: UartBus> {
    pub uart: U,
    pub parser: Parser,
    pub decoder: Decoder,
    pub leds: Leds,
    /// Answer the power key with "cancel power-down" at once (default on).
    pub auto_cancel_power: bool,
}

impl<U: UartBus> FrontPanel<U> {
    pub fn new(uart: U) -> Self {
        Self { uart, parser: Parser::default(), decoder: Decoder::default(), leds: Leds::default(), auto_cancel_power: true }
    }

    fn send(&mut self, cmd: u8, data: u8) {
        self.uart.write(&frame(cmd, data));
    }

    /// Start-up: all LEDs off.
    pub fn init(&mut self) {
        self.set_leds(Leds(0));
    }

    pub fn set_leds(&mut self, l: Leds) {
        for f in l.frames() {
            if self.uart.write(&f) != f.len() {
                return;
            }
        }
        self.leds = l;
    }

    /// The last step of the start-up: tells the MCU the UI runs.
    pub fn ui_loaded(&mut self) {
        self.send(cmd::POWER, cmd::UI_LOADED);
    }

    pub fn cancel_power_down(&mut self) {
        self.send(cmd::POWER, cmd::CANCEL_POWER_DOWN);
    }

    /// Power off: the frame goes twice back to back.
    pub fn power_off(&mut self) {
        self.send(cmd::POWER, cmd::POWER_OFF);
        self.send(cmd::POWER, cmd::POWER_OFF);
    }

    pub fn restart(&mut self) {
        self.send(cmd::POWER, cmd::RESTART);
    }

    /// Power-on mode: 5 or 4 (the "power status" setting).
    pub fn power_on_mode(&mut self, mode: u8) {
        self.send(cmd::POWER_ON_MODE, mode);
    }

    pub fn power_led_flash(&mut self, tenths_s: u8) {
        self.send(cmd::POWER_LED_FLASH, tenths_s);
    }

    /// Process one RX FIFO per dispatch, carrying a partial frame into the next poll.
    pub fn poll(&mut self, out: &mut impl FnMut(PanelEvent)) -> usize {
        let mut n = 0;
        makepad_os_core::safe_hw::drain_bounded(crate::uart::FIFO_DEPTH, || {
            let mut byte = [0];
            if self.uart.read(&mut byte) == 0 { return None; }
            let event = self.parser.push(byte[0]).and_then(|(c, d)| self.decoder.decode(c, d));
            if self.auto_cancel_power && event == Some(PanelEvent::Key { key: Key::Power, down: true }) {
                self.cancel_power_down();
            }
            Some(event)
        }, |event| {
            if let Some(e) = event {
                out(e);
                n += 1;
            }
        });
        n
    }

    /// Asks for the MCU firmware version and polls up to 100 x 2 ms for the answer (its data
    /// byte; the version reads as `data >> 4`). Key events arriving meanwhile go to `out`.
    pub fn firmware_version<C: Clock>(&mut self, clock: &C, out: &mut impl FnMut(PanelEvent)) -> Option<u8> {
        self.send(cmd::VERSION, cmd::VERSION_QUERY);
        let mut buf = [0u8; 16];
        for _ in 0..100 {
            let got = self.uart.read(&mut buf);
            for &b in &buf[..got] {
                if let Some((c, d)) = self.parser.push(b) {
                    if c == cmd::VERSION {
                        return Some(d);
                    }
                    if let Some(e) = self.decoder.decode(c, d) {
                        out(e);
                    }
                }
            }
            clock.wait(2_000_000);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::VecDeque;
    use alloc::vec::Vec;
    use core::cell::Cell;

    #[derive(Default)]
    struct Port {
        rx: VecDeque<u8>,
        tx: Vec<u8>,
    }
    impl UartBus for Port {
        fn read(&mut self, buf: &mut [u8]) -> usize {
            let n = buf.len().min(self.rx.len()).min(7); // arrives in pieces
            for b in buf.iter_mut().take(n) {
                *b = self.rx.pop_front().unwrap();
            }
            n
        }
        fn write(&mut self, data: &[u8]) -> usize {
            self.tx.extend_from_slice(data);
            data.len()
        }
    }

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

    #[test]
    fn crc_and_the_documented_frames() {
        assert_eq!(frame(5, 0), [0xfa, 0x05, 0x00, 0x27, 0xaf], "UI loaded");
        assert_eq!(frame(5, 1), [0xfa, 0x05, 0x01, 0x2e, 0xaf], "power off");
        assert_eq!(frame(5, 2), [0xfa, 0x05, 0x02, 0x35, 0xaf], "cancel power-down");
        assert_eq!(frame(5, 3), [0xfa, 0x05, 0x03, 0x3c, 0xaf], "restart");
        assert_eq!(frame(0xff, 5), [0xfa, 0xff, 0x05, 0x31, 0xaf], "power-on mode 5");
        assert_eq!(frame(0xff, 4), [0xfa, 0xff, 0x04, 0x38, 0xaf], "power-on mode 4");
        assert_eq!(frame(6, 0xbb), [0xfa, 0x06, 0xbb, 0x03, 0xaf], "version query");
        assert!((0..=255u16).all(|d| crc7(1, d as u8) < 0x80), "7-bit result");
    }

    #[test]
    fn keys_knobs_releases_and_garbage() {
        let mut p = FrontPanel::new(Port::default());
        let mut rx = Vec::new();
        rx.extend_from_slice(&[0x00, 0x13, 0xfa]); // noise, then a truncated head
        for (c, d) in [(0x11, 0x0c), (0x22, 0x00), (0x01, 0x8a), (0x01, 0xdb), (0x03, 0xec), (0x03, 0x00), (0x06, 0x30), (0x01, 0x77)] {
            rx.extend_from_slice(&frame(c, d));
        }
        let mut bad = frame(1, 0x0e);
        bad[3] ^= 1;
        rx.extend_from_slice(&bad);
        rx.extend_from_slice(&frame(0x01, 0x0e));
        p.uart.rx.extend(rx);
        let mut ev = Vec::new();
        assert_eq!(p.poll(&mut |e| ev.push(e)), 8);
        assert_eq!(
            ev,
            vec![
                PanelEvent::Key { key: Key::RunStop, down: true },
                PanelEvent::Key { key: Key::RunStop, down: false },
                PanelEvent::Turn { knob: Knob::HorizontalPosition, dir: 1 },
                PanelEvent::Turn { knob: Knob::VerticalScale, dir: -1 },
                PanelEvent::Push { knob: Knob::TriggerLevel, down: true },
                PanelEvent::Push { knob: Knob::TriggerLevel, down: false },
                PanelEvent::Unknown { cmd: 0x01, data: 0x77 },
                PanelEvent::Key { key: Key::Single, down: true },
            ]
        );
        assert_eq!(p.parser.bad_frames, 2, "the merged truncated head and the corrupted CRC were dropped");
        let mut more = Vec::new();
        p.poll(&mut |e| more.push(e));
        assert!(more.is_empty());
        assert_eq!(Key::from_code(0x1b), Some(Key::Power));
        assert_eq!((Key::from_code(0), Key::from_code(0x1c)), (None, None));
    }

    #[test]
    fn frontpanel_uart_rx_flood_bounded_test() {
        let mut panel = FrontPanel::new(Port::default());
        let depth = crate::uart::FIFO_DEPTH;
        panel.uart.rx.extend(core::iter::repeat_n(0, depth - 2));
        panel.uart.rx.extend(frame(1, Key::Power as u8));
        panel.uart.rx.extend(core::iter::repeat_n(0, depth));
        assert_eq!(panel.poll(&mut |_| panic!("incomplete frame")), 0);
        assert_eq!(panel.uart.rx.len(), depth + 3);
        assert_eq!(panel.poll(&mut |e| assert_eq!(e, PanelEvent::Key { key: Key::Power, down: true })), 1);
        assert_eq!(panel.uart.rx.len(), 3);
        assert_eq!(panel.uart.tx, frame(cmd::POWER, cmd::CANCEL_POWER_DOWN));
    }

    #[test]
    fn power_key_is_answered_and_leds_and_power_frames_go_out() {
        let mut p = FrontPanel::new(Port::default());
        p.init();
        assert_eq!(p.uart.tx, [frame(1, 0), frame(2, 0), frame(3, 0)].concat(), "all LEDs off at start");
        p.uart.tx.clear();
        p.uart.rx.extend(frame(0x09, 0x1b));
        let mut ev = Vec::new();
        p.poll(&mut |e| ev.push(e));
        assert_eq!(ev, vec![PanelEvent::Key { key: Key::Power, down: true }]);
        assert_eq!(p.uart.tx, frame(5, 2), "cancel power-down at once");
        p.uart.tx.clear();
        p.power_off();
        assert_eq!(p.uart.tx, [frame(5, 1), frame(5, 1)].concat(), "twice");

        let mut l = Leds::default();
        l.set(Leds::CH[0] | Leds::CH[2] | Leds::INTENSITY, true);
        l.set_run_state(RunLed::Run);
        l.set_run_state(RunLed::Stop);
        assert_eq!(l.0, 1 << 10 | 1 << 12 | 1 << 4 | 1 << 17);
        assert_eq!(l.frames(), [frame(1, 0x10), frame(2, 0x14), frame(3, 0x02)]);
        assert_eq!(Leds(Leds::ALL).frames(), [frame(1, 0xff), frame(2, 0xff), frame(3, 0x07)]);
    }

    #[test]
    fn version_query_and_virtio_codes() {
        let mut p = FrontPanel::new(Port::default());
        let clock = Clk::default();
        p.uart.rx.extend(frame(0x01, 0x0d));
        p.uart.rx.extend(frame(0x06, 0x20));
        let mut ev = Vec::new();
        assert_eq!(p.firmware_version(&clock, &mut |e| ev.push(e)), Some(0x20), "version 2.0");
        assert_eq!(ev, vec![PanelEvent::Key { key: Key::Auto, down: true }], "keys meanwhile are kept");
        assert_eq!(p.uart.tx, frame(6, 0xbb));
        let t0 = clock.now_ns();
        assert_eq!(p.firmware_version(&clock, &mut |_| {}), None);
        assert_eq!(clock.now_ns() - t0, 100 * 2_000_000, "gives up after 100 polls of 2 ms");

        let mut vi = Vec::new();
        to_virtio(&PanelEvent::Turn { knob: Knob::Multipurpose1, dir: -1 }, &mut |e| vi.push(e));
        let code = KNOB_KEY_BASE + 3 * 3 + 1;
        assert_eq!(vi, vec![VirtioInputEvent::new(EV_KEY, code, 1), VirtioInputEvent::new(EV_KEY, code, 0), VirtioInputEvent::new(EV_SYN, 0, 0)]);
        assert_eq!(evdev_code(&PanelEvent::Key { key: Key::Ref, down: true }), Some(0x2c0));
        assert_eq!(evdev_code(&PanelEvent::Key { key: Key::Power, down: true }), Some(KEY_POWER));
        assert_eq!(evdev_code(&PanelEvent::Push { knob: Knob::TriggerLevel, down: true }), Some(KNOB_KEY_BASE + 20));
        assert!(KNOB_KEY_BASE + 20 <= 0x2ff, "inside the evdev key space");
    }
}
