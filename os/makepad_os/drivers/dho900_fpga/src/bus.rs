//! The seams to the hardware: FPGA registers, software shadows, GPIO lines and the SPI1 link to
//! the Zynq boot monitor.
//!
//! Many FPGA registers are write-only (the TPU block reads 0) or are changed bit by bit, so the
//! driver keeps the last value it wrote of each ("shadow", `sN` in the protocol docs) and does
//! every read-modify-write on that copy. [`Fpga`] pairs a bus with its shadows.

use alloc::collections::BTreeMap;
use makepad_os_core::drv::Mmio;

/// 32-bit access to the FPGA's register window (BAR1). Register numbers are byte offsets.
pub trait FpgaBus {
    fn rd(&mut self, reg: u32) -> u32;
    fn wr(&mut self, reg: u32, v: u32);
    /// Writes a list in order.
    fn apply(&mut self, writes: &[RegWrite]) {
        for w in writes {
            self.wr(w.reg, w.val);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegWrite {
    pub reg: u32,
    pub val: u32,
}

impl RegWrite {
    pub const fn new(reg: u32, val: u32) -> Self {
        Self { reg, val }
    }
}

/// Any mapped register block (for instance `rk3399_pcie_xdma::Bar1Bus`) as an FPGA bus.
pub struct MmioFpga<M: Mmio>(pub M);

impl<M: Mmio> FpgaBus for MmioFpga<M> {
    fn rd(&mut self, reg: u32) -> u32 {
        self.0.r32(reg)
    }
    fn wr(&mut self, reg: u32, v: u32) {
        self.0.w32(reg, v)
    }
}

/// Last written value per register; unwritten registers read as 0 (their cold power-on shadow).
#[derive(Clone, Debug, Default)]
pub struct ShadowRegs {
    map: BTreeMap<u32, u32>,
}

impl ShadowRegs {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn get(&self, reg: u32) -> u32 {
        self.map.get(&reg).copied().unwrap_or(0)
    }
    pub fn set(&mut self, reg: u32, v: u32) {
        self.map.insert(reg, v);
    }
}

/// An FPGA bus with its shadows.
pub struct Fpga<B: FpgaBus> {
    pub bus: B,
    pub sh: ShadowRegs,
}

impl<B: FpgaBus> Fpga<B> {
    pub fn new(bus: B) -> Self {
        Self { bus, sh: ShadowRegs::new() }
    }

    pub fn rd(&mut self, reg: u32) -> u32 {
        self.bus.rd(reg)
    }

    /// Writes `v` and remembers it.
    pub fn wr(&mut self, reg: u32, v: u32) {
        self.sh.set(reg, v);
        self.bus.wr(reg, v);
    }

    /// Writes `v` without changing the shadow (one-off values such as a strobe with bit 31).
    pub fn wr_once(&mut self, reg: u32, v: u32) {
        self.bus.wr(reg, v);
    }

    /// Read-modify-write on the shadow; returns the written value.
    pub fn rmw(&mut self, reg: u32, f: impl FnOnce(u32) -> u32) -> u32 {
        let v = f(self.sh.get(reg));
        self.wr(reg, v);
        v
    }

    pub fn set_bits(&mut self, reg: u32, bits: u32) {
        self.rmw(reg, |s| s | bits);
    }

    pub fn clear_bits(&mut self, reg: u32, bits: u32) {
        self.rmw(reg, |s| s & !bits);
    }

    /// `s | bit`, then `s & !bit` (two writes).
    pub fn pulse(&mut self, reg: u32, bit: u32) {
        self.set_bits(reg, bit);
        self.clear_bits(reg, bit);
    }

    /// `s & !bit`, `s | bit`, `s & !bit` (three writes).
    pub fn pulse3(&mut self, reg: u32, bit: u32) {
        self.clear_bits(reg, bit);
        self.set_bits(reg, bit);
        self.clear_bits(reg, bit);
    }
}

/// One RK3399 GPIO line: bank 0..4, index 0..31 (`A0` = 0, `B0` = 8, `C0` = 16, `D0` = 24).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pin {
    pub bank: u8,
    pub idx: u8,
}

impl Pin {
    /// `Pin::new(4, 'A', 5)` = GPIO4_A5.
    pub const fn new(bank: u8, port: char, n: u8) -> Self {
        let p = match port {
            'A' => 0,
            'B' => 1,
            'C' => 2,
            'D' => 3,
            _ => panic!("GPIO port must be A..D"),
        };
        Self { bank, idx: p * 8 + n }
    }

    /// The Linux global line number (`bank * 32 + idx`), as the protocol docs quote them.
    pub const fn global(self) -> u32 {
        self.bank as u32 * 32 + self.idx as u32
    }
}

/// The DHO900 board's lines used by this crate.
pub mod pins {
    use super::Pin;
    pub const FAN_POWER: Pin = Pin::new(4, 'A', 5);
    pub const BEEPER: Pin = Pin::new(4, 'A', 3);
    pub const PLL_SDIO: Pin = Pin::new(0, 'A', 2);
    pub const PLL_SCLK: Pin = Pin::new(0, 'A', 3);
    pub const PLL_LE: Pin = Pin::new(0, 'A', 6);
    pub const AFE_MISO: Pin = Pin::new(2, 'B', 1);
    pub const AFE_MOSI: Pin = Pin::new(2, 'B', 2);
    pub const AFE_SCLK: Pin = Pin::new(2, 'B', 3);
    pub const AFE_CS: [Pin; 4] = [Pin::new(2, 'B', 4), Pin::new(2, 'A', 2), Pin::new(2, 'A', 5), Pin::new(2, 'A', 4)];
    pub const DAC_GEAR: [Pin; 4] = [Pin::new(4, 'D', 1), Pin::new(4, 'D', 2), Pin::new(4, 'D', 5), Pin::new(4, 'D', 6)];
    pub const AFG_IN: [Pin; 5] = [Pin::new(3, 'D', 2), Pin::new(3, 'D', 3), Pin::new(3, 'D', 4), Pin::new(3, 'D', 5), Pin::new(3, 'D', 6)];
    pub const FG_M2C: Pin = Pin::new(4, 'C', 5);
    pub const LA_PROBE_DETECT: Pin = Pin::new(3, 'D', 0);
}

/// GPIO lines; the SoC layer has already set their direction (outputs and inputs above).
pub trait GpioBus {
    fn set(&mut self, pin: Pin, high: bool);
    fn get(&mut self, pin: Pin) -> bool;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpiError;

/// SPI1 to the Zynq's boot monitor: mode 0, 8 bits per word, 10 MHz, write only.
pub trait SpiBus {
    fn write(&mut self, bytes: &[u8]) -> Result<(), SpiError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    struct Log(Vec<(u32, u32)>);
    impl FpgaBus for Log {
        fn rd(&mut self, _: u32) -> u32 {
            0
        }
        fn wr(&mut self, reg: u32, v: u32) {
            self.0.push((reg, v))
        }
    }

    #[test]
    fn shadows_pulses_and_pins() {
        let mut f = Fpga::new(Log(Vec::new()));
        f.wr(0x1000, 0x10);
        f.pulse(0x1000, 1);
        f.pulse3(0x1000, 0x10);
        f.wr_once(0x4004, 0x8000_0000);
        assert_eq!(f.bus.0, vec![(0x1000, 0x10), (0x1000, 0x11), (0x1000, 0x10), (0x1000, 0), (0x1000, 0x10), (0x1000, 0), (0x4004, 0x8000_0000)]);
        assert_eq!(f.sh.get(0x1000), 0, "pulses end cleared");
        assert_eq!(f.sh.get(0x4004), 0, "a one-off write leaves the shadow alone");
        f.bus.apply(&[RegWrite::new(1, 2)]);
        assert_eq!(f.bus.0.last(), Some(&(1, 2)));

        assert_eq!(pins::FAN_POWER.global(), 133, "GPIO4_A5");
        assert_eq!(pins::LA_PROBE_DETECT.global(), 120, "GPIO3_D0");
        assert_eq!(pins::DAC_GEAR.map(|p| p.global()), [153, 154, 157, 158]);
        assert_eq!(pins::AFG_IN[0].global(), 122);
        assert_eq!(pins::FG_M2C.global(), 149);
    }
}
