//! GPIO and firmware clock inspection through BAR1, per docs/hw-specs/rpi5-rp1-io.md §§4.3, 6.

use makepad_os_core::drv::{Clock, Mmio};
use crate::rp1::{Alias, APB_STRIDE, CLOCKS_MAIN, IO_BANK0, PADS_BANK0, SYS_RIO0};
use crate::{dsb, wait_ns};

pub const XOSC_HZ: u32 = 50_000_000;
pub const UART_NOMINAL_HZ: u32 = 48_000_000;

/// Read a board-supplied CLOCKS_MAIN register. Clock selectors and dividers need live verification.
pub fn clock_register(bar1: &impl Mmio, offset: u32) -> Option<u32> {
    (offset < 0x1000 && offset & 3 == 0).then(|| bar1.r32(CLOCKS_MAIN + offset))
}

const FUNCSEL: u32 = 0x1f;
const RIO: u32 = 5;
const OUTOVER: u32 = 3 << 12;
const OEOVER: u32 = 3 << 14;
const PAD_IE: u32 = 1 << 6;
const PAD_OD: u32 = 1 << 7;

/// A checked RP1 GPIO number split into its bank offset and local pin number.
#[derive(Clone, Copy, Debug)]
pub struct Pin {
    bank: u32,
    index: u32,
}

/// Pinmux and pad readback for comparison with the board's UART or Ethernet pin assignment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PinState {
    pub function: u8,
    pub pad: u32,
    pub input_high: bool,
    pub rio_output_enabled: bool,
}

impl Pin {
    pub const fn new(global: u8) -> Option<Self> {
        let (bank, first) = match global {
            0..=27 => (0, 0),
            28..=33 => (APB_STRIDE, 28),
            34..=53 => (2 * APB_STRIDE, 34),
            _ => return None,
        };
        Some(Self { bank, index: (global - first) as u32 })
    }

    const fn ctrl(self) -> u32 { IO_BANK0 + self.bank + 4 + 8 * self.index }
    const fn pad(self) -> u32 { PADS_BANK0 + self.bank + 4 + 4 * self.index }

    pub fn read(self, bar1: &impl Mmio) -> PinState {
        let rio = SYS_RIO0 + self.bank;
        let mask = 1 << self.index;
        PinState {
            function: (bar1.r32(self.ctrl()) & FUNCSEL) as u8,
            pad: bar1.r32(self.pad()),
            input_high: bar1.r32(rio + 8) & mask != 0,
            rio_output_enabled: bar1.r32(rio + 4) & mask != 0,
        }
    }

    /// Call only after an absent PHY on MDIO and confirmation of this active-low GPIO in the DTB.
    pub fn reset_phy_active_low(self, bar1: &impl Mmio, clock: &impl Clock) {
        let mask = 1 << self.index;
        let rio = SYS_RIO0 + self.bank;
        let set = Alias::Set as u32;
        let clear = Alias::Clear as u32;
        bar1.w32(self.pad() + set, PAD_IE);
        bar1.w32(self.pad() + clear, PAD_OD);
        // Establish the low level before enabling the output driver and selecting RIO.
        bar1.w32(rio + clear, mask);
        bar1.w32(rio + 4 + set, mask);
        let ctrl = bar1.r32(self.ctrl()) & !(FUNCSEL | OUTOVER | OEOVER);
        bar1.w32(self.ctrl(), ctrl | RIO);
        // Drain posted PCIe writes before measuring each minimum interval.
        bar1.r32(self.ctrl());
        dsb();
        wait_ns(clock, 10_000_000);
        bar1.w32(rio + set, mask);
        bar1.r32(rio);
        dsb();
        wait_ns(clock, 20_000_000);
    }
}

/// True if both UART0 header pins select function 4 [PROVISIONAL].
pub fn is_uart0_muxed(bar1: &impl Mmio) -> bool {
    [14, 15].into_iter().all(|index| {
        let pin = Pin { bank: 0, index };
        bar1.r32(pin.ctrl()) & FUNCSEL == 4
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{Regs, Timer};

    #[test]
    fn firmware_state_is_read_only() {
        let regs = Regs::default();
        regs.set(CLOCKS_MAIN + 8, 0x1234);
        assert_eq!(clock_register(&regs, 8), Some(0x1234));
        assert_eq!(clock_register(&regs, 2), None);
        assert_eq!(clock_register(&regs, 0x1000), None);
        regs.set(IO_BANK0 + 0x74, 0x104);
        assert!(!is_uart0_muxed(&regs));
        regs.set(IO_BANK0 + 0x7c, 4);
        assert!(is_uart0_muxed(&regs));

        assert_eq!(Pin::new(27).unwrap().ctrl(), 0x0d_00dc);
        assert_eq!(Pin::new(28).unwrap().ctrl(), 0x0d_4004);
        assert_eq!(Pin::new(33).unwrap().ctrl(), 0x0d_402c);
        assert_eq!(Pin::new(34).unwrap().ctrl(), 0x0d_8004);
        assert!(Pin::new(54).is_none());
        regs.set(0x0d_809c, 0x805);
        regs.set(0x0f_8050, 0x48);
        regs.set(0x0e_8008, 1 << 19);
        assert_eq!(Pin::new(53).unwrap().read(&regs), PinState {
            function: 5, pad: 0x48, input_high: true, rio_output_enabled: false,
        });
        assert!(regs.writes.borrow().is_empty());
    }

    #[test]
    fn phy_reset_uses_local_bit_and_preserves_unrelated_fields() {
        struct ResetClock<'a>(&'a Regs, Timer);
        impl Clock for ResetClock<'_> {
            fn now_ns(&self) -> u64 { self.1.now_ns() }
            fn wait(&self, ns: u64) {
                match self.0.writes.borrow().last() {
                    Some((0x0d_4024, _)) => assert_eq!(ns, 10_000_000),
                    Some((0x0e_6000, _)) => assert_eq!(ns, 20_000_000),
                    _ => panic!("unexpected reset interval"),
                }
                self.1.wait(ns);
            }
        }
        let regs = Regs::default();
        let clock = ResetClock(&regs, Timer::default());
        regs.set(0x0d_4024, 0xf21f);
        let start = clock.now_ns();
        Pin::new(32).unwrap().reset_phy_active_low(&regs, &clock);
        assert!(clock.now_ns() - start >= 30_000_000);
        assert_eq!(regs.writes.borrow().as_slice(), &[
            (0x0f_6014, 0x40), (0x0f_7014, 0x80),
            (0x0e_7000, 16), (0x0e_6004, 16),
            (0x0d_4024, 0x205), (0x0e_6000, 16),
        ]);
    }
}
