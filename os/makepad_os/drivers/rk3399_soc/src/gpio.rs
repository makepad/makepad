//! RK3399 GPIO: five DesignWare APB GPIO banks of 32 pins (groups A..D of 8), and the Rigol
//! DHO900 board's pin map.
//!
//! The data and direction registers take plain writes (no hiword mask on this SoC), so a
//! `Gpio` bank is changed read-modify-write: one owner per bank, or the caller serialises.

use crate::mmio::MmioSpace;
use crate::{SocError, SocResult};

pub const GPIO_BASES: [u64; 5] = [0xFF72_0000, 0xFF73_0000, 0xFF78_0000, 0xFF78_8000, 0xFF79_0000];

pub const SWPORTA_DR: u64 = 0x00;
pub const SWPORTA_DDR: u64 = 0x04;
pub const INTEN: u64 = 0x30;
pub const INTMASK: u64 = 0x34;
pub const INTTYPE_LEVEL: u64 = 0x38;
pub const INT_POLARITY: u64 = 0x3C;
pub const INTSTATUS: u64 = 0x40;
pub const RAW_INTSTATUS: u64 = 0x44;
pub const DEBOUNCE: u64 = 0x48;
pub const PORTA_EOI: u64 = 0x4C;
pub const EXT_PORTA: u64 = 0x50;
pub const LS_SYNC: u64 = 0x60;

/// One pin: `bank` 0..=4, `index` 0..=31 (group A = 0..7, B = 8..15, C = 16..23, D = 24..31).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pin {
    pub bank: u8,
    pub index: u8,
}

impl Pin {
    /// `GPIO<bank>_<group><n>`, checked at compile time when used in a `const`.
    pub const fn new(bank: u8, group: char, n: u8) -> Self {
        let g = match group {
            'A' => 0,
            'B' => 1,
            'C' => 2,
            'D' => 3,
            _ => panic!("GPIO group is A..D"),
        };
        assert!(bank <= 4 && n <= 7, "GPIO bank 0..4, pin 0..7");
        Self { bank, index: g * 8 + n }
    }

    /// Parses `"GPIO4_A5"` (case-insensitive).
    pub fn parse(name: &str) -> Option<Self> {
        let b = name.as_bytes();
        if b.len() != 8 || !b[..4].eq_ignore_ascii_case(b"GPIO") || b[5] != b'_' {
            return None;
        }
        let bank = b[4].checked_sub(b'0').filter(|&v| v <= 4)?;
        let group = b[6].to_ascii_uppercase().checked_sub(b'A').filter(|&v| v <= 3)?;
        let n = b[7].checked_sub(b'0').filter(|&v| v <= 7)?;
        Some(Self { bank, index: group * 8 + n })
    }

    pub const fn base(self) -> u64 {
        GPIO_BASES[self.bank as usize]
    }

    pub const fn mask(self) -> u32 {
        1 << self.index
    }

    /// The group letter and number, for messages.
    pub fn group_pin(self) -> (char, u8) {
        ((b'A' + self.index / 8) as char, self.index % 8)
    }
}

/// How a pin's interrupt fires.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrqTrigger {
    LevelLow,
    LevelHigh,
    EdgeFalling,
    EdgeRising,
}

/// What a board pin is for and how it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinUse {
    /// Driven by the SoC, starting at this level.
    Output(bool),
    Input,
}

/// One named pin of the board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoardPin {
    pub name: &'static str,
    pub pin: Pin,
    pub usage: PinUse,
}

const fn bp(name: &'static str, bank: u8, group: char, n: u8, usage: PinUse) -> BoardPin {
    BoardPin { name, pin: Pin::new(bank, group, n), usage }
}

/// Rigol DHO900 (DHO924S) pins, from the board's device tree and its documented protocols.
pub mod dho900 {
    use super::{bp, BoardPin, Pin, PinUse};

    /// Cooling fan power, active high. It must be on from the first milliseconds of boot.
    pub const FAN_POWER: Pin = Pin::new(4, 'A', 5);
    /// Piezo beeper, toggled in software (no PWM block on this line).
    pub const BEEPER: Pin = Pin::new(4, 'A', 3);
    pub const BACKLIGHT_EN: Pin = Pin::new(1, 'C', 2);
    pub const PANEL_RESET: Pin = Pin::new(1, 'C', 4);
    pub const TOUCH_IRQ: Pin = Pin::new(4, 'A', 6);
    pub const TOUCH_RESET: Pin = Pin::new(4, 'A', 7);
    /// PCIe PERST# to the acquisition FPGA, active low.
    pub const PCIE_PERST_N: Pin = Pin::new(2, 'C', 2);
    pub const GMAC_PHY_RESET: Pin = Pin::new(3, 'B', 7);
    /// LMX2582 PLL three-wire bus.
    pub const PLL_SDIO: Pin = Pin::new(0, 'A', 2);
    pub const PLL_SCLK: Pin = Pin::new(0, 'A', 3);
    pub const PLL_LE: Pin = Pin::new(0, 'A', 6);
    /// Analog front end, bit-banged SPI mode 0.
    pub const AFE_SCLK: Pin = Pin::new(2, 'B', 3);
    pub const AFE_MOSI: Pin = Pin::new(2, 'B', 2);
    pub const AFE_MISO: Pin = Pin::new(2, 'B', 1);
    pub const AFE_CS: [Pin; 4] = [Pin::new(2, 'B', 4), Pin::new(2, 'A', 2), Pin::new(2, 'A', 5), Pin::new(2, 'A', 4)];
    /// Offset DAC range gear.
    pub const DAC_RANGE: [Pin; 4] = [Pin::new(4, 'D', 1), Pin::new(4, 'D', 2), Pin::new(4, 'D', 5), Pin::new(4, 'D', 6)];
    /// Built-in generator output relays and attenuators.
    pub const AFG: [Pin; 5] = [Pin::new(3, 'D', 2), Pin::new(3, 'D', 3), Pin::new(3, 'D', 4), Pin::new(3, 'D', 5), Pin::new(3, 'D', 6)];
    pub const LA_PROBE_DETECT: Pin = Pin::new(3, 'D', 0);
    /// Hardware revision straps, least significant first.
    pub const HW_REV: [Pin; 4] = [Pin::new(0, 'A', 4), Pin::new(0, 'B', 0), Pin::new(0, 'B', 3), Pin::new(0, 'B', 4)];
    pub const FG_M2C_GPIO: Pin = Pin::new(4, 'C', 5);

    const LOW: PinUse = PinUse::Output(false);
    const HIGH: PinUse = PinUse::Output(true);
    const IN: PinUse = PinUse::Input;

    /// Every named pin with its starting state. PERST# and the PHY reset start asserted (low);
    /// the fan starts on.
    pub const PINS: &[BoardPin] = &[
        bp("fan_power", 4, 'A', 5, HIGH),
        bp("beeper", 4, 'A', 3, LOW),
        bp("backlight_en", 1, 'C', 2, LOW),
        bp("panel_reset", 1, 'C', 4, LOW),
        bp("touch_irq", 4, 'A', 6, IN),
        bp("touch_reset", 4, 'A', 7, LOW),
        bp("pcie_perst_n", 2, 'C', 2, LOW),
        bp("gmac_phy_reset", 3, 'B', 7, LOW),
        bp("pll_sdio", 0, 'A', 2, LOW),
        bp("pll_sclk", 0, 'A', 3, LOW),
        bp("pll_le", 0, 'A', 6, HIGH),
        bp("afe_sclk", 2, 'B', 3, LOW),
        bp("afe_mosi", 2, 'B', 2, LOW),
        bp("afe_miso", 2, 'B', 1, IN),
        bp("afe_cs0", 2, 'B', 4, HIGH),
        bp("afe_cs1", 2, 'A', 2, HIGH),
        bp("afe_cs2", 2, 'A', 5, HIGH),
        bp("afe_cs3", 2, 'A', 4, HIGH),
        bp("dac_range0", 4, 'D', 1, LOW),
        bp("dac_range1", 4, 'D', 2, LOW),
        bp("dac_range2", 4, 'D', 5, LOW),
        bp("dac_range3", 4, 'D', 6, LOW),
        bp("afg0", 3, 'D', 2, LOW),
        bp("afg1", 3, 'D', 3, LOW),
        bp("afg2", 3, 'D', 4, LOW),
        bp("afg3", 3, 'D', 5, LOW),
        bp("afg4", 3, 'D', 6, LOW),
        bp("la_probe_detect", 3, 'D', 0, IN),
        bp("hw_rev0", 0, 'A', 4, IN),
        bp("hw_rev1", 0, 'B', 0, IN),
        bp("hw_rev2", 0, 'B', 3, IN),
        bp("hw_rev3", 0, 'B', 4, IN),
        bp("fg_m2c_gpio", 4, 'C', 5, IN),
    ];

    pub fn by_name(name: &str) -> Option<&'static BoardPin> {
        PINS.iter().find(|p| p.name == name)
    }
}

/// The GPIO banks.
pub struct Gpio<M: MmioSpace> {
    mmio: M,
}

impl<M: MmioSpace> Gpio<M> {
    pub fn new(mmio: M) -> Self {
        Self { mmio }
    }

    fn set_bits(&self, reg: u64, mask: u32, on: bool) {
        self.mmio.modify32(reg, mask, if on { mask } else { 0 });
    }

    /// Makes `pin` an output at `level`. The level is latched before the direction changes,
    /// so the pin never glitches to the other level.
    pub fn set_output(&self, pin: Pin, level: bool) {
        self.set_bits(pin.base() + SWPORTA_DR, pin.mask(), level);
        self.set_bits(pin.base() + SWPORTA_DDR, pin.mask(), true);
    }

    pub fn set_input(&self, pin: Pin) {
        self.set_bits(pin.base() + SWPORTA_DDR, pin.mask(), false);
    }

    pub fn write(&self, pin: Pin, level: bool) {
        self.set_bits(pin.base() + SWPORTA_DR, pin.mask(), level);
    }

    /// The pin's level as the pad sees it.
    pub fn read(&self, pin: Pin) -> bool {
        self.mmio.read32(pin.base() + EXT_PORTA) & pin.mask() != 0
    }

    pub fn is_output(&self, pin: Pin) -> bool {
        self.mmio.read32(pin.base() + SWPORTA_DDR) & pin.mask() != 0
    }

    /// Sets the trigger of `pin`'s interrupt and enables it unmasked. The pin must be an input.
    pub fn enable_irq(&self, pin: Pin, trigger: IrqTrigger) {
        let base = pin.base();
        let (edge, high) = match trigger {
            IrqTrigger::LevelLow => (false, false),
            IrqTrigger::LevelHigh => (false, true),
            IrqTrigger::EdgeFalling => (true, false),
            IrqTrigger::EdgeRising => (true, true),
        };
        // Masked and disabled while its type changes, so no stale edge fires.
        self.set_bits(base + INTMASK, pin.mask(), true);
        self.set_bits(base + INTEN, pin.mask(), false);
        self.set_bits(base + INTTYPE_LEVEL, pin.mask(), edge);
        self.set_bits(base + INT_POLARITY, pin.mask(), high);
        if edge {
            self.mmio.write32(base + PORTA_EOI, pin.mask());
        }
        self.set_bits(base + INTEN, pin.mask(), true);
        self.set_bits(base + INTMASK, pin.mask(), false);
    }

    pub fn disable_irq(&self, pin: Pin) {
        self.set_bits(pin.base() + INTMASK, pin.mask(), true);
        self.set_bits(pin.base() + INTEN, pin.mask(), false);
    }

    /// The bank's pending (unmasked) interrupts.
    pub fn pending(&self, bank: u8) -> SocResult<u32> {
        let base = *GPIO_BASES.get(bank as usize).ok_or(SocError::InvalidArg)?;
        Ok(self.mmio.read32(base + INTSTATUS))
    }

    /// Clears an edge interrupt (a level interrupt clears when its level goes).
    pub fn ack(&self, pin: Pin) {
        self.mmio.write32(pin.base() + PORTA_EOI, pin.mask());
    }

    /// Puts every board pin of `pins` into its starting state.
    pub fn apply_board(&self, pins: &[BoardPin]) {
        for p in pins {
            match p.usage {
                PinUse::Output(level) => self.set_output(p.pin, level),
                PinUse::Input => self.set_input(p.pin),
            }
        }
    }

    /// The four hardware-revision straps as a number.
    pub fn hw_revision(&self) -> u8 {
        dho900::HW_REV.iter().enumerate().fold(0, |acc, (i, &p)| acc | (u8::from(self.read(p)) << i))
    }
}

/// Turns the DHO900 cooling fan on with two register writes and nothing else: no clock, pinmux
/// or allocation, so the earliest boot code can call it. GPIO4's clock runs from reset and
/// GPIO4_A5's IOMUX resets to GPIO.
pub fn fan_on_early<M: MmioSpace>(mmio: &M) {
    let pin = dho900::FAN_POWER;
    mmio.modify32(pin.base() + SWPORTA_DR, 0, pin.mask());
    mmio.modify32(pin.base() + SWPORTA_DDR, 0, pin.mask());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmio::MockMmio;
    use std::collections::BTreeSet;

    #[test]
    fn pins_parse_and_board_map_is_consistent() {
        assert_eq!(Pin::parse("GPIO4_A5"), Some(Pin { bank: 4, index: 5 }), "fan");
        assert_eq!(Pin::parse("gpio2_c2"), Some(Pin { bank: 2, index: 18 }), "PERST#, lower case");
        assert_eq!(Pin::parse("GPIO3_D6"), Some(Pin { bank: 3, index: 30 }));
        for bad in ["GPIO5_A0", "GPIO4_E0", "GPIO4_A8", "GPIO4A5", "GPI04_A5", ""] {
            assert_eq!(Pin::parse(bad), None, "{bad} is not a pin");
        }
        assert_eq!(dho900::FAN_POWER.base(), 0xFF79_0000, "GPIO4 base");
        assert_eq!(dho900::FAN_POWER.mask(), 1 << 5, "fan is bit 5");
        assert_eq!(dho900::PCIE_PERST_N.mask(), 1 << 18, "PERST# is GPIO2 bit 18");
        assert_eq!(dho900::GMAC_PHY_RESET, Pin { bank: 3, index: 15 }, "GPIO3_B7");
        assert_eq!(dho900::PLL_LE.group_pin(), ('A', 6));

        let mut seen = BTreeSet::new();
        for p in dho900::PINS {
            assert!(seen.insert(p.pin), "{} shares its pin with another entry", p.name);
            assert_eq!(dho900::by_name(p.name).map(|b| b.pin), Some(p.pin));
        }
        assert_eq!(dho900::by_name("fan_power").unwrap().usage, PinUse::Output(true), "fan starts on");
        assert_eq!(dho900::by_name("pcie_perst_n").unwrap().usage, PinUse::Output(false), "PERST# starts asserted");
        for (named, consts) in [("afe_cs", &dho900::AFE_CS[..]), ("dac_range", &dho900::DAC_RANGE[..]), ("afg", &dho900::AFG[..]), ("hw_rev", &dho900::HW_REV[..])] {
            for (i, &pin) in consts.iter().enumerate() {
                let name = std::format!("{named}{i}");
                assert_eq!(dho900::by_name(&name).map(|b| b.pin), Some(pin), "{name} matches its constant");
            }
        }
    }

    #[test]
    fn gpio_output_input_irq_and_early_fan() {
        let m = MockMmio::new();
        let fan = dho900::FAN_POWER;
        fan_on_early(&m);
        assert_eq!(m.writes(), [(0xFF79_0000, 1 << 5), (0xFF79_0004, 1 << 5)], "data latched high before the direction");

        let g = Gpio::new(&m);
        m.clear_writes();
        m.set(0xFF78_0000 + SWPORTA_DR, 0xFFFF_FFFF);
        g.set_output(dho900::PCIE_PERST_N, false);
        assert_eq!(m.get(0xFF78_0000 + SWPORTA_DR), !(1 << 18), "only PERST# went low");
        assert!(g.is_output(dho900::PCIE_PERST_N));
        assert!(g.is_output(fan) && m.get(fan.base()) & fan.mask() != 0, "fan is an output, high");
        g.set_input(dho900::TOUCH_IRQ);
        assert!(!g.is_output(dho900::TOUCH_IRQ));

        m.set(0xFF72_0000 + EXT_PORTA, (1 << 4) | (1 << 11));
        assert_eq!(g.hw_revision(), 0b0101, "straps GPIO0_A4 and GPIO0_B3 high");

        g.enable_irq(dho900::TOUCH_IRQ, IrqTrigger::EdgeFalling);
        let base = 0xFF79_0000;
        let bit = 1 << 6;
        assert_eq!(m.get(base + INTTYPE_LEVEL) & bit, bit, "edge");
        assert_eq!(m.get(base + INT_POLARITY) & bit, 0, "falling");
        assert_eq!(m.get(base + INTEN) & bit, bit, "enabled");
        assert_eq!(m.get(base + INTMASK) & bit, 0, "unmasked");
        assert_eq!(m.writes_to(base + PORTA_EOI), [bit], "a stale edge was cleared");
        m.set(base + INTSTATUS, bit);
        assert_eq!(g.pending(4), Ok(bit));
        assert_eq!(g.pending(5), Err(SocError::InvalidArg));
        g.ack(dho900::TOUCH_IRQ);
        assert_eq!(m.writes_to(base + PORTA_EOI), [bit, bit]);
        g.enable_irq(dho900::LA_PROBE_DETECT, IrqTrigger::LevelHigh);
        assert_eq!(m.get(0xFF78_8000 + INT_POLARITY) & (1 << 24), 1 << 24, "level high");
        assert_eq!(m.get(0xFF78_8000 + INTTYPE_LEVEL) & (1 << 24), 0, "level");
        g.disable_irq(dho900::TOUCH_IRQ);
        assert_eq!(m.get(base + INTEN) & bit, 0);

        let m = MockMmio::new();
        Gpio::new(&m).apply_board(dho900::PINS);
        assert_eq!(m.get(0xFF79_0000 + SWPORTA_DR) & (1 << 5), 1 << 5, "board state: fan on");
        assert_eq!(m.get(0xFF78_0000 + SWPORTA_DDR) & (1 << 18), 1 << 18, "board state: PERST# driven");
        assert_eq!(m.get(0xFF78_0000 + SWPORTA_DR) & (1 << 18), 0, "board state: PERST# low");
        assert_eq!(m.get(0xFF78_0000 + SWPORTA_DDR) & (1 << 9), 0, "board state: AFE MISO input");
    }
}
