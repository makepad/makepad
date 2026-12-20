//! BCM2712 UART10, per docs/hw-specs/rpi5-bcm2712-soc.md §4.1.
#![forbid(unsafe_code)]

use core::sync::atomic::AtomicBool;
use makepad_os_core::{console_ring::try_tx_text, drv::Mmio, safe_hw::poll_bounded};

pub const BASE: u64 = 0x10_7d00_1000;
pub const CLOCK_HZ: u32 = 44_236_800;
const BAUD: u32 = 115_200;
const DR: u32 = 0;
const ECR: u32 = 4;
const FR: u32 = 0x18;
const BUSY: u32 = 1 << 3;
const RX_EMPTY: u32 = 1 << 4;
const TX_FULL: u32 = 1 << 5;
const IBRD: u32 = 0x24;
const FBRD: u32 = 0x28;
const LCR_H: u32 = 0x2c;
const CR: u32 = 0x30;
const ENABLE: u32 = 1;
const TX: u32 = 1 << 8;
const RX: u32 = 1 << 9;
const IMSC: u32 = 0x38;
const ICR: u32 = 0x44;

pub struct Pl011<M> {
    regs: M,
    pending_lf: AtomicBool,
}

impl<M: Mmio> Pl011<M> {
    pub const fn new(regs: M) -> Self {
        Self { regs, pending_lf: AtomicBool::new(false) }
    }

    /// Keep a working firmware console at its original baud. Only change
    /// divisors on an idle UART. A busy port can be retried later.
    pub fn init(&self, clock_hz: u32) -> bool {
        let control = self.regs.r32(CR);
        if control & (ENABLE | TX) == (ENABLE | TX) {
            self.regs.w32(IMSC, 0);
            if control & RX == 0 { self.regs.w32(CR, control | RX); }
            return true;
        }

        // Round the whole divisor in units of 1/64 so rounding can carry into IBRD.
        let divisor = (u64::from(clock_hz) * 4 + u64::from(BAUD / 2)) / u64::from(BAUD);
        if !(64..(1 << 22)).contains(&divisor) || self.regs.r32(FR) & BUSY != 0 { return false; }
        self.regs.w32(CR, 0);
        self.regs.w32(IMSC, 0);
        self.regs.w32(LCR_H, 0);
        self.regs.w32(IBRD, divisor as u32 >> 6);
        self.regs.w32(FBRD, divisor as u32 & 63);
        self.regs.w32(LCR_H, (3 << 5) | (1 << 4));
        self.regs.w32(ICR, 0x7ff);
        self.regs.w32(CR, ENABLE | TX | RX);
        true
    }

    pub fn try_write(&self, byte: u8) -> bool {
        if self.regs.r32(FR) & TX_FULL != 0 { return false; }
        self.regs.w32(DR, u32::from(byte));
        true
    }

    pub fn try_read(&self) -> Option<u8> {
        if self.regs.r32(FR) & RX_EMPTY != 0 { return None; }
        let data = self.regs.r32(DR);
        if data & 0xf00 != 0 {
            self.regs.w32(ECR, 0);
            return None;
        }
        Some(data as u8)
    }

    /// Return the prefix consumed without waiting for the FIFO.
    pub fn transmit(&self, bytes: &[u8]) -> usize {
        try_tx_text(bytes, &self.pending_lf, |byte| self.try_write(byte))
    }

    /// Polled boot logging. Bound a stalled FIFO to 2 ms (over twenty
    /// character times) and return the input prefix consumed, including CRLF
    /// expansion. The caller serializes writers and may resume at that offset.
    pub fn write(&self, bytes: &[u8], now_ns: impl Fn() -> u64) -> usize {
        try_tx_text(bytes, &self.pending_lf, |byte| {
            self.try_write(byte) || poll_bounded(&now_ns, 2_000_000, 200_000,
                || Ok(self.try_write(byte).then_some(())), core::hint::spin_loop).is_ok()
        })
    }
}

/// Register file shared by the board's 32-bit MMIO tests.
#[cfg(test)]
pub(super) mod mock {
    use core::cell::{Cell, RefCell};
    use makepad_os_core::drv::Mmio;
    use alloc::vec::Vec;

    #[derive(Default)]
    pub struct Registers {
        words: [Cell<u32>; 32],
        pub writes: RefCell<Vec<(u32, u32)>>,
    }

    impl Registers {
        pub fn set(&self, off: u32, val: u32) { self.words[off as usize / 4].set(val); }
    }

    impl Mmio for Registers {
        fn r8(&self, _: u32) -> u8 { panic!("unexpected byte read") }
        fn r16(&self, _: u32) -> u16 { panic!("unexpected halfword read") }
        fn w8(&self, _: u32, _: u8) { panic!("unexpected byte write") }
        fn w16(&self, _: u32, _: u16) { panic!("unexpected halfword write") }
        fn r32(&self, off: u32) -> u32 {
            assert_eq!(off % 4, 0);
            self.words[off as usize / 4].get()
        }
        fn w32(&self, off: u32, v: u32) {
            assert_eq!(off % 4, 0);
            self.set(off, v);
            self.writes.borrow_mut().push((off, v));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    #[test]
    fn baud_is_latched_after_divisors_and_before_enable() {
        for (clock, integer, fraction) in [(CLOCK_HZ, 24, 0), (48_000_000, 26, 3)] {
            let regs = mock::Registers::default();
            let port = Pl011::new(&regs);
            assert!(port.init(clock));
            assert_eq!(&*regs.writes.borrow(), &[
                (CR, 0), (IMSC, 0), (LCR_H, 0), (IBRD, integer), (FBRD, fraction),
                (LCR_H, 0x70), (ICR, 0x7ff), (CR, 0x301),
            ]);
        }
    }

    #[test]
    fn preserves_firmware_divisors_and_refuses_busy_reprogramming() {
        let regs = mock::Registers::default();
        let port = Pl011::new(&regs);
        assert!(!port.init(0));
        regs.set(FR, BUSY);
        assert!(!port.init(CLOCK_HZ));
        regs.set(CR, ENABLE | TX);
        assert!(port.init(CLOCK_HZ));
        assert_eq!(&*regs.writes.borrow(), &[(IMSC, 0), (CR, 0x301)]);
    }

    #[test]
    fn fifo_backpressure_rx_errors_and_early_logging() {
        let regs = mock::Registers::default();
        let port = Pl011::new(&regs);
        regs.set(FR, TX_FULL | RX_EMPTY);
        assert_eq!(port.try_read(), None);
        assert!(!port.try_write(b'x'));
        let now = Cell::new(0);
        assert_eq!(port.write(b"x", || now.replace(now.get() + 1_000_000)), 0);
        assert!(regs.writes.borrow().is_empty());
        regs.set(FR, 0);
        regs.set(DR, 0x241);
        assert_eq!(port.try_read(), None);
        regs.set(DR, 0x41);
        assert_eq!(port.try_read(), Some(b'A'));
        assert_eq!(port.write(b"B\n", || 0), 2);
        assert_eq!(&*regs.writes.borrow(), &[(ECR, 0), (DR, 66), (DR, 13), (DR, 10)]);
    }
}
