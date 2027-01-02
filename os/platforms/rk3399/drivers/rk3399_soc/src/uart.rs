//! DesignWare APB UART (16550-compatible, 32-bit register stride) with software rings: UART0
//! talks to the DHO900 front-panel MCU, UART2 is the console. Any base and input clock works:
//! the bases and the clock below are the RK3399's.

use crate::mmio::{poll_until, MmioSpace};
use crate::{SocError, SocResult};

pub const UART0_BASE: u64 = 0xFF18_0000;
pub const UART2_BASE: u64 = 0xFF1A_0000;
/// The UART input clock on the DHO900 (24 MHz crystal).
pub const UART_CLK_HZ: u64 = 24_000_000;

pub const RBR_THR_DLL: u64 = 0x00;
pub const IER_DLH: u64 = 0x04;
pub const IIR_FCR: u64 = 0x08;
pub const LCR: u64 = 0x0C;
pub const MCR: u64 = 0x10;
pub const LSR: u64 = 0x14;
pub const USR: u64 = 0x7C;
pub const TFL: u64 = 0x80;
pub const RFL: u64 = 0x84;
pub const SRR: u64 = 0x88;

pub const LCR_DLAB: u32 = 1 << 7;
pub const LCR_8N1: u32 = 0x03;
pub const FCR_ENABLE_RESET: u32 = 0x07;
pub const LSR_DR: u32 = 1 << 0;
pub const LSR_OE: u32 = 1 << 1;
pub const LSR_PE: u32 = 1 << 2;
pub const LSR_FE: u32 = 1 << 3;
pub const LSR_BI: u32 = 1 << 4;
pub const LSR_THRE: u32 = 1 << 5;
pub const USR_BUSY: u32 = 1 << 0;
pub const FIFO_DEPTH: usize = 64;

/// The 16x divisor for `baud` from `clk_hz`, rounded to nearest, and the error in parts per
/// thousand. Refused past 3 % (no receiver locks on that).
pub fn divisor(clk_hz: u64, baud: u64) -> SocResult<(u16, u64)> {
    if baud == 0 {
        return Err(SocError::InvalidArg);
    }
    let div = (clk_hz + 8 * baud) / (16 * baud);
    if div == 0 || div > 0xFFFF {
        return Err(SocError::InvalidArg);
    }
    let actual = clk_hz / (16 * div);
    let err_ppt = actual.abs_diff(baud) * 1000 / baud;
    if err_ppt > 30 {
        return Err(SocError::InvalidArg);
    }
    Ok((div as u16, err_ppt))
}

/// A fixed ring of bytes; a full ring drops the oldest byte and counts it.
pub struct Ring<const N: usize> {
    buf: [u8; N],
    head: usize,
    len: usize,
    pub dropped: u64,
}

impl<const N: usize> Default for Ring<N> {
    fn default() -> Self {
        Self { buf: [0; N], head: 0, len: 0, dropped: 0 }
    }
}

impl<const N: usize> Ring<N> {
    pub fn push(&mut self, b: u8) {
        if self.len == N {
            self.head = (self.head + 1) % N;
            self.len -= 1;
            self.dropped += 1;
        }
        self.buf[(self.head + self.len) % N] = b;
        self.len += 1;
    }
    pub fn pop(&mut self) -> Option<u8> {
        if self.len == 0 {
            return None;
        }
        let b = self.buf[self.head];
        self.head = (self.head + 1) % N;
        self.len -= 1;
        Some(b)
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Line errors seen so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LineErrors {
    pub overrun: u32,
    pub parity: u32,
    pub framing: u32,
    pub breaks: u32,
}

pub struct Uart<M: MmioSpace> {
    mmio: M,
    base: u64,
    pub rx: Ring<1024>,
    pub tx: Ring<1024>,
    pub errors: LineErrors,
}

impl<M: MmioSpace> Uart<M> {
    pub fn new(mmio: M, base: u64) -> Self {
        Self { mmio, base, rx: Ring::default(), tx: Ring::default(), errors: LineErrors::default() }
    }

    fn r(&self, off: u64) -> u32 {
        self.mmio.read32(self.base + off)
    }
    fn w(&self, off: u64, v: u32) {
        self.mmio.write32(self.base + off, v)
    }

    /// 8N1 at `baud`, FIFOs on and emptied, interrupts off. The DesignWare UART ignores `LCR`
    /// writes while busy, so this waits for the line to go idle first.
    pub fn init(&mut self, clk_hz: u64, baud: u64) -> SocResult<()> {
        let (div, _) = divisor(clk_hz, baud)?;
        self.w(IER_DLH, 0);
        self.w(IIR_FCR, FCR_ENABLE_RESET);
        poll_until(&self.mmio, 20_000, || self.r(USR) & USR_BUSY == 0)?;
        self.w(LCR, LCR_DLAB | LCR_8N1);
        self.w(RBR_THR_DLL, u32::from(div & 0xFF));
        self.w(IER_DLH, u32::from(div >> 8));
        self.w(LCR, LCR_8N1);
        if self.r(LCR) != LCR_8N1 {
            return Err(SocError::Io);
        }
        self.w(MCR, 0x03); // DTR, RTS
        Ok(())
    }

    /// Moves bytes between the hardware FIFOs and the rings without waiting.
    pub fn poll(&mut self) {
        // A continuously asserted DR must leave time for TX and other devices.
        makepad_os_core::safe_hw::drain_bounded(FIFO_DEPTH, || {
            let lsr = self.mmio.read32(self.base + LSR);
            self.errors.overrun = self.errors.overrun.saturating_add(u32::from(lsr & LSR_OE != 0));
            self.errors.parity = self.errors.parity.saturating_add(u32::from(lsr & LSR_PE != 0));
            self.errors.framing = self.errors.framing.saturating_add(u32::from(lsr & LSR_FE != 0));
            self.errors.breaks = self.errors.breaks.saturating_add(u32::from(lsr & LSR_BI != 0));
            (lsr & LSR_DR != 0).then(|| self.mmio.read32(self.base + RBR_THR_DLL) as u8)
        }, |b| self.rx.push(b));
        if self.r(LSR) & LSR_THRE != 0 {
            // THRE with the FIFO on: the whole FIFO has room.
            for _ in 0..FIFO_DEPTH {
                let Some(b) = self.tx.pop() else { break };
                self.w(RBR_THR_DLL, u32::from(b));
            }
        }
    }

    /// Queues `bytes` and starts sending them.
    pub fn send(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.tx.push(b);
        }
        self.poll();
    }

    /// Sends `bytes` and waits until the transmitter has taken them all.
    pub fn send_blocking(&mut self, bytes: &[u8]) -> SocResult<()> {
        self.send(bytes);
        let start = self.mmio.now_us();
        while !self.tx.is_empty() {
            if self.mmio.now_us().wrapping_sub(start) > 1_000_000 {
                return Err(SocError::Timeout);
            }
            self.mmio.delay_us(10);
            self.poll();
        }
        Ok(())
    }

    pub fn recv(&mut self) -> Option<u8> {
        self.poll();
        self.rx.pop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmio::{MockDevice, MockMmio, MockRegs};
    use std::collections::VecDeque;
    use std::vec::Vec;

    #[derive(Default)]
    struct Line {
        incoming: VecDeque<u8>,
        sent: Vec<u8>,
        lsr_errors: u32,
        busy_reads: u32,
        dlab: bool,
    }

    impl MockDevice for Line {
        fn read(&mut self, regs: &mut MockRegs, addr: u64) -> Option<u32> {
            match addr - UART0_BASE {
                LSR => {
                    let e = core::mem::take(&mut self.lsr_errors);
                    Some(LSR_THRE | e | u32::from(!self.incoming.is_empty()))
                }
                RBR_THR_DLL if !self.dlab => Some(u32::from(self.incoming.pop_front().unwrap_or(0))),
                USR => {
                    if self.busy_reads > 0 {
                        self.busy_reads -= 1;
                        Some(USR_BUSY)
                    } else {
                        Some(0)
                    }
                }
                _ => {
                    let _ = regs;
                    None
                }
            }
        }
        fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
            match addr - UART0_BASE {
                LCR => {
                    self.dlab = v & LCR_DLAB != 0;
                    regs.set(addr, v);
                    true
                }
                RBR_THR_DLL if !self.dlab => {
                    self.sent.push(v as u8);
                    true
                }
                _ => false,
            }
        }
    }

    #[test]
    fn uart_rx_flood_leaves_room_for_tx() {
        let m = MockMmio::with_device(Line::default());
        m.dev.borrow_mut().incoming.extend(core::iter::repeat_n(0xff, FIFO_DEPTH * 2));
        let mut u = Uart::new(&m, UART0_BASE);
        u.send(&[1]);
        assert_eq!(u.rx.len(), FIFO_DEPTH);
        assert_eq!(m.dev.borrow().sent, [1]);
        assert_eq!(m.dev.borrow().incoming.len(), FIFO_DEPTH);
    }

    #[test]
    fn uart_divisors_init_rings_and_line_errors() {
        assert_eq!(divisor(24_000_000, 115_200), Ok((13, 1)), "13: 115384 baud, 0.16 %");
        assert_eq!(divisor(24_000_000, 9_600).unwrap().0, 156);
        assert_eq!(divisor(24_000_000, 1_500_000), Ok((1, 0)));
        assert!(divisor(24_000_000, 1_000_000).is_err(), "24 MHz cannot make 1 Mbaud within 3 %");
        for (clk, baud) in [(16_000_000, 1_000_000), (32_000_000, 2_000_000), (48_000_000, 3_000_000)] {
            assert_eq!(divisor(clk, baud), Ok((1, 0)), "{baud} baud from its own input clock");
        }

        let m = MockMmio::with_device(Line { busy_reads: 3, ..Line::default() });
        let mut u = Uart::new(&m, UART0_BASE);
        u.init(UART_CLK_HZ, 115_200).unwrap();
        assert_eq!(m.writes_to(UART0_BASE + RBR_THR_DLL), [13], "DLL");
        assert_eq!(m.writes_to(UART0_BASE + LCR), [LCR_DLAB | LCR_8N1, LCR_8N1], "divisor latch, then 8N1");
        assert_eq!(m.dev.borrow().busy_reads, 0, "init waited out the busy line");

        u.send_blocking(&[0xFA, 0x05, 0x00, 0x27, 0xAF]).unwrap();
        assert_eq!(m.dev.borrow().sent, [0xFA, 0x05, 0x00, 0x27, 0xAF], "a front-panel frame went out");

        m.dev.borrow_mut().incoming.extend([1, 2, 3]);
        m.dev.borrow_mut().lsr_errors = LSR_OE | LSR_FE;
        assert_eq!(u.recv(), Some(1));
        assert_eq!((u.recv(), u.recv(), u.recv()), (Some(2), Some(3), None));
        assert_eq!(u.errors, LineErrors { overrun: 1, framing: 1, ..LineErrors::default() }, "line errors counted");

        let mut ring = Ring::<4>::default();
        for b in 0..6 {
            ring.push(b);
        }
        assert_eq!(ring.dropped, 2, "a full ring drops the oldest");
        assert_eq!((ring.pop(), ring.len()), (Some(2), 3));
    }
}
