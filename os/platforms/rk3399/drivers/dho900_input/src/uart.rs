//! UART0 of the RK3399 (a DesignWare 16550-compatible UART at 0xff18_0000, registers 4 bytes
//! apart) as the front panel's byte stream: 1 500 000 baud from the 24 MHz UART clock (divisor
//! 1), 8N1, FIFOs on.

use crate::UartBus;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use makepad_os_core::drv::Mmio;

pub const UART0_BASE: u64 = 0xff18_0000;
pub const UART_CLOCK_HZ: u32 = 24_000_000;
pub const FIFO_DEPTH: usize = 64;

// This MMIO bus has no timer. Allow for the slowest baud probe (9600) but
// give up on a stalled transmitter while the caller owns the panel lock.
const TX_READY_POLLS: u32 = 200_000;

pub mod reg {
    pub const RBR_THR_DLL: u32 = 0x00;
    pub const IER_DLH: u32 = 0x04;
    pub const FCR: u32 = 0x08;
    pub const LCR: u32 = 0x0c;
    pub const MCR: u32 = 0x10;
    pub const LSR: u32 = 0x14;
    pub const USR: u32 = 0x7c;
}

pub mod bits {
    pub const LCR_DLAB: u32 = 1 << 7;
    pub const LCR_8N1: u32 = 0x03;
    pub const FCR_ENABLE_RESET: u32 = 0x07;
    pub const LSR_DR: u32 = 1 << 0;
    pub const LSR_THRE: u32 = 1 << 5;
    pub const LSR_ERRORS: u32 = 0x1e;
    pub const IER_RX: u32 = 1 << 0;
    pub const USR_BUSY: u32 = 1 << 0;
}

pub struct Dw8250<M: Mmio> {
    pub m: M,
    pub rx_errors: u32,
}

impl<M: Mmio> Dw8250<M> {
    pub fn new(m: M) -> Self {
        Self { m, rx_errors: 0 }
    }

    pub const fn divisor(clock_hz: u32, baud: u32) -> u32 {
        (clock_hz + 8 * baud) / (16 * baud)
    }

    /// 8N1 at `baud`, FIFOs reset and on, receive interrupt on.
    pub fn init(&mut self, baud: u32) {
        // The divisor latch is writable only while the UART is idle.
        makepad_os_core::safe_hw::drain_bounded(10_000, || {
            (self.m.r32(reg::USR) & bits::USR_BUSY != 0).then(|| self.m.r32(reg::RBR_THR_DLL))
        }, |_| {});
        let div = Self::divisor(UART_CLOCK_HZ, baud);
        self.m.w32(reg::LCR, bits::LCR_DLAB | bits::LCR_8N1);
        self.m.w32(reg::RBR_THR_DLL, div & 0xff);
        self.m.w32(reg::IER_DLH, (div >> 8) & 0xff);
        self.m.w32(reg::LCR, bits::LCR_8N1);
        self.m.w32(reg::FCR, bits::FCR_ENABLE_RESET);
        self.m.w32(reg::MCR, 0);
        self.m.w32(reg::IER_DLH, bits::IER_RX);
    }

    /// Whether `read` has something to return.
    pub fn readable(&self) -> bool {
        self.m.r32(reg::LSR) & bits::LSR_DR != 0
    }
}

impl<M: Mmio> UartBus for Dw8250<M> {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        let mut n = 0;
        while n < buf.len() {
            let lsr = self.m.r32(reg::LSR);
            if lsr & bits::LSR_ERRORS != 0 {
                self.rx_errors = self.rx_errors.saturating_add(1);
            }
            if lsr & bits::LSR_DR == 0 {
                break;
            }
            buf[n] = self.m.r32(reg::RBR_THR_DLL) as u8;
            n += 1;
        }
        n
    }

    fn write(&mut self, data: &[u8]) -> usize {
        for (sent, &b) in data.iter().enumerate() {
            let mut remaining = TX_READY_POLLS;
            while self.m.r32(reg::LSR) & bits::LSR_THRE == 0 {
                remaining -= 1;
                if remaining == 0 {
                    return sent;
                }
                core::hint::spin_loop();
            }
            self.m.w32(reg::RBR_THR_DLL, u32::from(b));
        }
        data.len()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineWake {
    /// The receive interrupt.
    Raised,
    /// The sleep ended for something else.
    Interrupted,
    TimedOut,
    /// Nobody hands the line out any more.
    Gone,
}

/// The receive interrupt, from the side that sleeps on it.
pub trait RxLine {
    /// Turns it on again; false when the line is not to be relied on.
    fn arm(&self) -> bool;
    fn wait(&self, timeout_ns: u64) -> LineWake;
}

/// Sleeps until the receiver has something. A line that stays silent costs time and never a
/// byte: the receiver is looked at after every sleep.
pub struct RxWait {
    /// The line raised its interrupt before.
    proven: AtomicBool,
    /// Bytes in a row that came without it.
    missed: AtomicU32,
}

impl RxWait {
    /// Between two looks without the line. The FIFO takes 64 bytes, 0.4 ms at full speed, and
    /// a key is one packet of 5.
    pub const POLL_NS: u64 = 8_000_000;
    /// The longest sleep on a line that never raised its interrupt.
    pub const UNPROVEN_NS: u64 = 100_000_000;
    /// The longest sleep on one that did.
    pub const AUDIT_NS: u64 = 10_000_000_000;
    pub const MISSED_LIMIT: u32 = 3;

    pub const fn new() -> Self {
        Self { proven: AtomicBool::new(false), missed: AtomicU32::new(0) }
    }

    /// Whether `ready` held after a sleep of at most `timeout_ns`; it can end much sooner.
    pub fn wait(&self, line: Option<&impl RxLine>, sleep: impl Fn(u64), ready: impl Fn() -> bool, timeout_ns: u64) -> bool {
        if ready() {
            return true;
        }
        let usable = self.missed.load(Ordering::Relaxed) < Self::MISSED_LIMIT;
        let Some(line) = line.filter(|line| usable && line.arm()) else {
            sleep(timeout_ns.min(Self::POLL_NS));
            return ready();
        };
        let longest = if self.proven.load(Ordering::Relaxed) { Self::AUDIT_NS } else { Self::UNPROVEN_NS };
        let wake = line.wait(timeout_ns.min(longest));
        if wake == LineWake::Gone {
            sleep(timeout_ns.min(Self::POLL_NS));
        }
        let ready = ready();
        match wake {
            LineWake::Raised => {
                self.proven.store(true, Ordering::Relaxed);
                self.missed.store(0, Ordering::Relaxed);
            }
            LineWake::TimedOut if ready => {
                self.missed.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
        ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::VecDeque;
    use alloc::vec::Vec;
    use core::cell::RefCell;

    #[derive(Default)]
    struct Regs {
        rx: VecDeque<u8>,
        writes: Vec<(u32, u32)>,
        lcr: u32,
        stall_after: Option<usize>,
        stalled_polls: u32,
    }

    struct Sim(RefCell<Regs>);
    impl Mmio for Sim {
        fn r8(&self, o: u32) -> u8 {
            self.r32(o) as u8
        }
        fn r16(&self, o: u32) -> u16 {
            self.r32(o) as u16
        }
        fn r32(&self, o: u32) -> u32 {
            let mut r = self.0.borrow_mut();
            match o {
                reg::LSR if r.stall_after == Some(r.writes.len()) => {
                    r.stalled_polls += 1;
                    assert!(r.stalled_polls <= TX_READY_POLLS, "exceeded the TX poll budget");
                    0
                }
                reg::LSR => bits::LSR_THRE | (!r.rx.is_empty()) as u32,
                reg::RBR_THR_DLL => r.rx.pop_front().map_or(0, u32::from),
                reg::LCR => r.lcr,
                _ => 0,
            }
        }
        fn w8(&self, o: u32, v: u8) {
            self.w32(o, v.into())
        }
        fn w16(&self, o: u32, v: u16) {
            self.w32(o, v.into())
        }
        fn w32(&self, o: u32, v: u32) {
            let mut r = self.0.borrow_mut();
            if o == reg::LCR {
                r.lcr = v;
            }
            r.writes.push((o, v));
        }
    }

    #[test]
    fn init_reads_and_writes() {
        assert_eq!(Dw8250::<Sim>::divisor(24_000_000, 1_500_000), 1);
        assert_eq!(Dw8250::<Sim>::divisor(24_000_000, 115_200), 13);
        let mut u = Dw8250::new(Sim(RefCell::new(Regs::default())));
        u.init(1_500_000);
        assert_eq!(&u.m.0.borrow().writes[..4], &[(reg::LCR, 0x83), (reg::RBR_THR_DLL, 1), (reg::IER_DLH, 0), (reg::LCR, 0x03)], "divisor 1, 8N1");
        u.m.0.borrow_mut().rx.extend([0xfa, 0x01, 0x0c]);
        let mut b = [0u8; 8];
        assert_eq!(u.read(&mut b), 3);
        assert_eq!(&b[..3], &[0xfa, 0x01, 0x0c]);
        assert_eq!(u.read(&mut b), 0);
        u.m.0.borrow_mut().writes.clear();
        assert_eq!(u.write(&[0xfa, 0xaf]), 2);
        assert_eq!(u.m.0.borrow().writes, vec![(0, 0xfa), (0, 0xaf)]);
    }

    #[test]
    fn stalled_tx_returns_only_the_sent_prefix() {
        for sent in [0, 1] {
            let regs = Regs { stall_after: Some(sent), ..Regs::default() };
            let mut u = Dw8250::new(Sim(RefCell::new(regs)));
            assert_eq!(u.write(&[0xfa, 0xaf]), sent);
            let regs = u.m.0.borrow();
            assert_eq!(regs.stalled_polls, TX_READY_POLLS);
            assert_eq!(regs.writes, &[(reg::RBR_THR_DLL, 0xfa)][..sent]);
        }
    }

    #[test]
    fn short_led_frame_stops_the_batch_and_keeps_last_complete_state() {
        let regs = Regs { stall_after: Some(6), ..Regs::default() };
        let mut panel = crate::FrontPanel::new(Dw8250::new(Sim(RefCell::new(regs))));
        let leds = crate::Leds(crate::Leds::ALL);
        panel.set_leds(leds);
        assert_eq!(panel.leds, crate::Leds::default());
        assert_eq!(panel.uart.m.0.borrow().writes.len(), 6);
        panel.uart.m.0.borrow_mut().stall_after = None;
        panel.set_leds(leds);
        assert_eq!(panel.leds, leds);
    }

    struct Line {
        armed: bool,
        wakes: RefCell<VecDeque<LineWake>>,
        slept: RefCell<Vec<u64>>,
    }
    impl RxLine for Line {
        fn arm(&self) -> bool {
            self.armed
        }
        fn wait(&self, timeout_ns: u64) -> LineWake {
            self.slept.borrow_mut().push(timeout_ns);
            self.wakes.borrow_mut().pop_front().unwrap_or(LineWake::TimedOut)
        }
    }

    #[test]
    fn the_reader_sleeps_on_the_line_and_polls_when_it_stays_silent() {
        let line = |armed, wakes: &[LineWake]| Line { armed, wakes: RefCell::new(wakes.iter().copied().collect()), slept: Default::default() };
        let polls = RefCell::new(Vec::new());
        let sleep = |ns| polls.borrow_mut().push(ns);
        // The answers of `ready`, before and after the sleep.
        let looks = |before: bool, after: bool| {
            let first = core::cell::Cell::new(true);
            move || if first.replace(false) { before } else { after }
        };

        let good = line(true, &[LineWake::TimedOut, LineWake::Interrupted, LineWake::Raised, LineWake::TimedOut]);
        let wait = RxWait::new();
        assert!(wait.wait(Some(&good), sleep, || true, u64::MAX), "a waiting byte needs no sleep");
        assert!(!wait.wait(Some(&good), sleep, || false, u64::MAX));
        assert!(!wait.wait(Some(&good), sleep, || false, 5));
        assert!(wait.wait(Some(&good), sleep, looks(false, true), u64::MAX));
        assert!(!wait.wait(Some(&good), sleep, || false, u64::MAX));
        assert_eq!(*good.slept.borrow(), [RxWait::UNPROVEN_NS, 5, RxWait::UNPROVEN_NS, RxWait::AUDIT_NS]);
        assert!(polls.borrow().is_empty());

        let silent = line(true, &[]);
        let wait = RxWait::new();
        for _ in 0..RxWait::MISSED_LIMIT + 2 {
            assert!(wait.wait(Some(&silent), sleep, looks(false, true), u64::MAX), "no byte is lost");
        }
        assert_eq!(silent.slept.borrow().len(), RxWait::MISSED_LIMIT as usize);
        assert_eq!(*polls.borrow(), [RxWait::POLL_NS; 2]);

        polls.borrow_mut().clear();
        let wait = RxWait::new();
        assert!(!wait.wait(Some(&line(false, &[])), sleep, || false, u64::MAX));
        assert!(!wait.wait(Some(&line(true, &[LineWake::Gone])), sleep, || false, u64::MAX));
        assert!(!wait.wait(None::<&Line>, sleep, || false, 7));
        assert_eq!(*polls.borrow(), [RxWait::POLL_NS, RxWait::POLL_NS, 7]);
    }
}
