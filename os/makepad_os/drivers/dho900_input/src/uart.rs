//! UART0 of the RK3399 (a DesignWare 16550-compatible UART at 0xff18_0000, registers 4 bytes
//! apart) as the front panel's byte stream: 1 500 000 baud from the 24 MHz UART clock (divisor
//! 1), 8N1, FIFOs on.

use crate::UartBus;
use makepad_os_core::drv::Mmio;

pub const UART0_BASE: u64 = 0xff18_0000;
pub const UART_CLOCK_HZ: u32 = 24_000_000;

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
        let mut spins = 0;
        while self.m.r32(reg::USR) & bits::USR_BUSY != 0 && spins < 10_000 {
            let _ = self.m.r32(reg::RBR_THR_DLL);
            spins += 1;
        }
        let div = Self::divisor(UART_CLOCK_HZ, baud);
        self.m.w32(reg::LCR, bits::LCR_DLAB | bits::LCR_8N1);
        self.m.w32(reg::RBR_THR_DLL, div & 0xff);
        self.m.w32(reg::IER_DLH, (div >> 8) & 0xff);
        self.m.w32(reg::LCR, bits::LCR_8N1);
        self.m.w32(reg::FCR, bits::FCR_ENABLE_RESET);
        self.m.w32(reg::MCR, 0);
        self.m.w32(reg::IER_DLH, bits::IER_RX);
    }
}

impl<M: Mmio> UartBus for Dw8250<M> {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        let mut n = 0;
        while n < buf.len() {
            let lsr = self.m.r32(reg::LSR);
            if lsr & bits::LSR_ERRORS != 0 {
                self.rx_errors += 1;
            }
            if lsr & bits::LSR_DR == 0 {
                break;
            }
            buf[n] = self.m.r32(reg::RBR_THR_DLL) as u8;
            n += 1;
        }
        n
    }

    fn write(&mut self, data: &[u8]) {
        for &b in data {
            while self.m.r32(reg::LSR) & bits::LSR_THRE == 0 {}
            self.m.w32(reg::RBR_THR_DLL, u32::from(b));
        }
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
        u.write(&[0xfa, 0xaf]);
        assert_eq!(u.m.0.borrow().writes, vec![(0, 0xfa), (0, 0xaf)]);
    }
}
