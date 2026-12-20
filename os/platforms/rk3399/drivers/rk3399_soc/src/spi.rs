//! Rockchip SPI master (polled, 8-bit frames), as SPI1 talks to the DHO900's FPGA boot monitor
//! at 10 MHz in mode 0.
//!
//! A transfer keeps the 32-entry transmit FIFO topped up and drains the receive FIFO as it
//! fills, so every byte sent has its received byte, in order.

use crate::mmio::{poll_until, MmioSpace};
use crate::{SocError, SocResult};
use makepad_os_core::safe_hw::{poll_bounded, PollError};

pub const SPI1_BASE: u64 = 0xFF1D_0000;

pub const CTRLR0: u64 = 0x00;
pub const CTRLR1: u64 = 0x04;
pub const ENR: u64 = 0x08;
pub const SER: u64 = 0x0C;
pub const BAUDR: u64 = 0x10;
pub const TXFTLR: u64 = 0x14;
pub const RXFTLR: u64 = 0x18;
pub const TXFLR: u64 = 0x1C;
pub const RXFLR: u64 = 0x20;
pub const SR: u64 = 0x24;
pub const IPR: u64 = 0x28;
pub const IMR: u64 = 0x2C;
pub const ISR: u64 = 0x30;
pub const RISR: u64 = 0x34;
pub const ICR: u64 = 0x38;
pub const DMACR: u64 = 0x3C;
pub const TXDR: u64 = 0x400;
pub const RXDR: u64 = 0x800;

pub const CTRLR0_DFS_8BIT: u32 = 1 << 0;
pub const CTRLR0_SCPH: u32 = 1 << 6;
pub const CTRLR0_SCPOL: u32 = 1 << 7;
/// Byte (not half-word) APB transfers of 8-bit frames.
pub const CTRLR0_BHT_8BIT: u32 = 1 << 13;
pub const CTRLR0_XFM_TR: u32 = 0 << 18;
pub const CTRLR0_OPM_MASTER: u32 = 0 << 20;
pub const SR_BUSY: u32 = 1 << 0;
pub const SR_TF_FULL: u32 = 1 << 1;
pub const SR_TF_EMPTY: u32 = 1 << 2;
pub const SR_RF_EMPTY: u32 = 1 << 3;
pub const FIFO_DEPTH: u32 = 32;
const TIMEOUT_US: u64 = 100_000;

/// SPI clock polarity/phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpiMode {
    Mode0,
    Mode1,
    Mode2,
    Mode3,
}

impl SpiMode {
    fn bits(self) -> u32 {
        match self {
            Self::Mode0 => 0,
            Self::Mode1 => CTRLR0_SCPH,
            Self::Mode2 => CTRLR0_SCPOL,
            Self::Mode3 => CTRLR0_SCPOL | CTRLR0_SCPH,
        }
    }
}

/// The `BAUDR` divisor (even, 2..=65534) for at most `target_hz` from `clk_hz`.
pub fn baud_divisor(clk_hz: u64, target_hz: u64) -> SocResult<u16> {
    if target_hz == 0 {
        return Err(SocError::InvalidArg);
    }
    let div = clk_hz.div_ceil(target_hz).max(2);
    let div = div + (div & 1);
    u16::try_from(div).map_err(|_| SocError::InvalidArg).and_then(|d| if d == 0 { Err(SocError::InvalidArg) } else { Ok(d) })
}

pub struct Spi<M: MmioSpace> {
    mmio: M,
    base: u64,
    ctrlr0: u32,
    baudr: u16,
    pub clk_hz: u64,
}

impl<M: MmioSpace> Spi<M> {
    pub fn new(mmio: M, base: u64) -> Self {
        Self { mmio, base, ctrlr0: 0, baudr: 2, clk_hz: 0 }
    }

    fn r(&self, off: u64) -> u32 {
        self.mmio.read32(self.base + off)
    }
    fn w(&self, off: u64, v: u32) {
        self.mmio.write32(self.base + off, v)
    }

    /// Configures 8-bit master transfers in `mode` at most `hz` from the controller's input
    /// clock. Returns the SCLK rate reached.
    pub fn configure(&mut self, clk_hz: u64, hz: u64, mode: SpiMode) -> SocResult<u64> {
        self.baudr = baud_divisor(clk_hz, hz)?;
        self.ctrlr0 = CTRLR0_DFS_8BIT | CTRLR0_BHT_8BIT | CTRLR0_XFM_TR | CTRLR0_OPM_MASTER | mode.bits();
        self.clk_hz = clk_hz;
        self.w(ENR, 0);
        self.w(IMR, 0);
        self.w(ICR, 0x1F);
        Ok(clk_hz / u64::from(self.baudr))
    }

    /// Full-duplex transfer with chip select `cs` held for its whole length. `rx`, when given,
    /// is as long as `tx`.
    pub fn transfer(&mut self, cs: u8, tx: &[u8], mut rx: Option<&mut [u8]>) -> SocResult<()> {
        if cs > 1 || rx.as_ref().is_some_and(|r| r.len() != tx.len()) || self.clk_hz == 0 {
            return Err(SocError::InvalidArg);
        }
        self.w(ENR, 0);
        self.w(CTRLR0, self.ctrlr0);
        self.w(BAUDR, u32::from(self.baudr));
        self.w(SER, 1 << cs);
        self.w(ENR, 1);
        let result = self.pump(tx, &mut rx);
        let idle = poll_until(&self.mmio, TIMEOUT_US, || self.r(SR) & SR_BUSY == 0);
        self.w(ENR, 0);
        self.w(SER, 0);
        result.and(idle)
    }

    fn pump(&self, tx: &[u8], rx: &mut Option<&mut [u8]>) -> SocResult<()> {
        if tx.is_empty() { return Ok(()); }
        let (mut sent, mut got) = (0usize, 0usize);
        // Allow wire time plus the stall budget. Each step either receives a
        // byte or waits at least a microsecond, even with a stalled time base.
        let wire_us = (tx.len() as u128 * 8_000_000 * u128::from(self.baudr)).div_ceil(u128::from(self.clk_hz));
        let budget = TIMEOUT_US.saturating_add(u64::try_from(wire_us).unwrap_or(u64::MAX));
        let steps = u32::try_from(budget.saturating_add(tx.len() as u64)).unwrap_or(u32::MAX);
        poll_bounded(|| self.mmio.now_us().wrapping_mul(1000), budget.saturating_mul(1000), steps, || {
            // Never more than a FIFO's worth in flight, so the receive FIFO cannot overflow.
            let in_flight = (sent - got) as u32;
            let level = self.r(TXFLR);
            if level > FIFO_DEPTH { return Err(PollError::BusFault); }
            let room = FIFO_DEPTH - level.max(in_flight);
            for _ in 0..(room as usize).min(tx.len() - sent) {
                self.w(TXDR, u32::from(tx[sent]));
                sent += 1;
            }
            let ready = self.r(RXFLR);
            if ready as usize > sent - got { return Err(PollError::BusFault); }
            for _ in 0..ready {
                let b = self.r(RXDR) as u8;
                if let Some(buf) = rx.as_deref_mut() { buf[got] = b; }
                got += 1;
            }
            if ready == 0 { self.mmio.delay_us(1); }
            Ok((got == tx.len()).then_some(()))
        }, || {}).map_err(|e| match e {
            PollError::BusFault => SocError::Io,
            _ => SocError::Timeout,
        })
    }

    pub fn write(&mut self, cs: u8, tx: &[u8]) -> SocResult<()> {
        self.transfer(cs, tx, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmio::{MockDevice, MockMmio, MockRegs};
    use std::collections::VecDeque;
    use std::vec::Vec;

    /// A target that answers each byte with its complement, and records what it was sent
    /// while selected.
    #[derive(Default)]
    struct Target {
        rx_fifo: VecDeque<u8>,
        seen: Vec<u8>,
        max_rx_fifo: usize,
    }

    impl MockDevice for Target {
        fn read(&mut self, _regs: &mut MockRegs, addr: u64) -> Option<u32> {
            match addr - SPI1_BASE {
                RXFLR => Some(self.rx_fifo.len() as u32),
                RXDR => Some(u32::from(self.rx_fifo.pop_front().unwrap_or(0xEE))),
                TXFLR => Some(0),
                SR => Some(SR_TF_EMPTY | if self.rx_fifo.is_empty() { SR_RF_EMPTY } else { 0 }),
                _ => None,
            }
        }
        fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
            if addr == SPI1_BASE + TXDR {
                assert_eq!(regs.get(SPI1_BASE + ENR), 1, "TXDR written while disabled");
                assert_ne!(regs.get(SPI1_BASE + SER), 0, "TXDR written with no chip select");
                self.seen.push(v as u8);
                self.rx_fifo.push_back(!(v as u8));
                self.max_rx_fifo = self.max_rx_fifo.max(self.rx_fifo.len());
                return true;
            }
            false
        }
    }

    #[test]
    fn spi_rejects_impossible_fifo_counts_and_releases_cs() {
        let m = MockMmio::new();
        let mut spi = Spi::new(&m, SPI1_BASE);
        spi.configure(100_000_000, 10_000_000, SpiMode::Mode0).unwrap();
        for n in [2, FIFO_DEPTH + 1, u32::MAX] {
            m.set(SPI1_BASE + RXFLR, n);
            assert_eq!(spi.write(0, &[1]), Err(SocError::Io));
            assert_eq!(m.get(SPI1_BASE + ENR), 0);
            assert_eq!(m.get(SPI1_BASE + SER), 0);
        }
    }

    #[test]
    fn spi_divisor_mode0_transfer_and_fifo_bound() {
        assert_eq!(baud_divisor(100_000_000, 10_000_000), Ok(10));
        assert_eq!(baud_divisor(50_000_000, 10_000_000), Ok(6), "5 rounds up to the even 6: 8.3 MHz, never faster");
        assert_eq!(baud_divisor(10_000_000, 50_000_000), Ok(2), "the floor is 2");
        assert!(baud_divisor(1_000_000_000_000, 1).is_err(), "too slow for 16 bits");

        let m = MockMmio::with_device(Target::default());
        let mut spi = Spi::new(&m, SPI1_BASE);
        assert_eq!(spi.write(0, &[1]), Err(SocError::InvalidArg), "not configured yet");
        assert_eq!(spi.configure(100_000_000, 10_000_000, SpiMode::Mode0), Ok(10_000_000));

        let tx: Vec<u8> = (0..100u32).map(|i| (i * 7) as u8).collect();
        let mut rx = std::vec![0u8; 100];
        spi.transfer(0, &tx, Some(&mut rx)).unwrap();
        assert_eq!(m.dev.borrow().seen, tx, "every byte sent in order");
        assert!(rx.iter().zip(&tx).all(|(r, t)| *r == !*t), "every received byte matches its sent byte");
        assert!(m.dev.borrow().max_rx_fifo <= FIFO_DEPTH as usize, "receive FIFO never overfilled");
        let ctrl = m.get(SPI1_BASE + CTRLR0);
        assert_eq!(ctrl & (CTRLR0_SCPH | CTRLR0_SCPOL), 0, "mode 0");
        assert_eq!(ctrl & 0b11, 1, "8-bit frames");
        assert_eq!(m.get(SPI1_BASE + BAUDR), 10);
        assert_eq!(m.get(SPI1_BASE + ENR), 0, "disabled after the transfer");
        assert_eq!(m.get(SPI1_BASE + SER), 0, "chip select released");
        assert_eq!(m.writes_to(SPI1_BASE + SER), [1, 0], "CS0 held for the whole transfer");

        assert_eq!(spi.transfer(2, &[0], None), Err(SocError::InvalidArg), "SPI1 has CS0 and CS1");
        let mut short = [0u8; 2];
        assert_eq!(spi.transfer(0, &[1, 2, 3], Some(&mut short)), Err(SocError::InvalidArg), "rx length must match");
        spi.configure(100_000_000, 1_000_000, SpiMode::Mode3).unwrap();
        spi.write(1, b"\rBOOT\r").unwrap();
        assert_eq!(m.get(SPI1_BASE + CTRLR0) & (CTRLR0_SCPH | CTRLR0_SCPOL), CTRLR0_SCPH | CTRLR0_SCPOL, "mode 3");
        assert!(m.dev.borrow().seen.ends_with(b"\rBOOT\r"));
    }
}
