//! Clock and reset unit (CRU, PMUCRU) and general register files (GRF, PMUGRF) of the RK3399.
//!
//! Almost every control register of these blocks takes a *hiword-mask* write: bits 31:16 say
//! which of bits 15:0 the write changes, so no read-modify-write (and no lock) is needed.
//!
//! * CRU / PMUCRU: clock gates (1 = gated, i.e. off), soft resets (1 = held in reset), clock
//!   selects (muxes and dividers).
//! * GRF / PMUGRF: pin function (IOMUX, 2 bits per pin), pull (2 bits per pin), IO voltage
//!   domains. GPIO0 and GPIO1 are in the PMU domain (PMUGRF), GPIO2..4 in the GRF.

use crate::mmio::MmioSpace;
use crate::{SocError, SocResult};

pub const CRU_BASE: u64 = 0xFF76_0000;
pub const PMUCRU_BASE: u64 = 0xFF75_0000;
pub const GRF_BASE: u64 = 0xFF77_0000;
pub const PMUGRF_BASE: u64 = 0xFF32_0000;
pub const PMU_BASE: u64 = 0xFF31_0000;

/// CRU register offsets: `CLKSEL_CON0` .. `CLKSEL_CON107`, `CLKGATE_CON0` .. `CLKGATE_CON34`,
/// `SOFTRST_CON0` .. `SOFTRST_CON20`.
pub const CRU_CLKSEL_CON0: u64 = 0x100;
pub const CRU_CLKGATE_CON0: u64 = 0x300;
pub const CRU_SOFTRST_CON0: u64 = 0x400;
pub const CRU_CLKSEL_COUNT: u16 = 108;
pub const CRU_CLKGATE_COUNT: u16 = 35;
pub const CRU_SOFTRST_COUNT: u16 = 21;

/// PMUCRU register offsets.
pub const PMUCRU_CLKSEL_CON0: u64 = 0x080;
pub const PMUCRU_CLKGATE_CON0: u64 = 0x100;
pub const PMUCRU_SOFTRST_CON0: u64 = 0x110;
pub const PMUCRU_CLKSEL_COUNT: u16 = 12;
pub const PMUCRU_CLKGATE_COUNT: u16 = 3;
pub const PMUCRU_SOFTRST_COUNT: u16 = 2;

/// GRF: IOMUX of GPIO2A..GPIO4D (4 registers per bank), then pulls of the same pins.
pub const GRF_GPIO2A_IOMUX: u64 = 0xE000;
pub const GRF_GPIO2A_P: u64 = 0xE040;
/// IO voltage select of the GRF-domain supplies (bit set = 1.8 V).
pub const GRF_IO_VSEL: u64 = 0xE640;
pub const GRF_SOC_CON0: u64 = 0xE200;
/// PMUGRF: IOMUX of GPIO0A..GPIO1D, then their pulls.
pub const PMUGRF_GPIO0A_IOMUX: u64 = 0x0000;
pub const PMUGRF_GPIO0A_P: u64 = 0x0040;
/// PMUGRF `SOC_CON0`: bit 9 is the PMU IO domain's 1.8 V select.
pub const PMUGRF_SOC_CON0: u64 = 0x0180;

/// `(mask << 16) | value`: the hiword-mask write of `value` to the bits in `mask`.
pub const fn hiword(mask: u16, value: u16) -> u32 {
    ((mask as u32) << 16) | (value & mask) as u32
}

/// Which clock-and-reset unit a gate or reset bit lives in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CruUnit {
    Cru,
    PmuCru,
}

/// One clock gate: bit `bit` of `CLKGATE_CON<con>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GateBit {
    pub unit: CruUnit,
    pub con: u16,
    pub bit: u8,
}

/// One soft reset: bit `bit` of `SOFTRST_CON<con>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResetBit {
    pub unit: CruUnit,
    pub con: u16,
    pub bit: u8,
}

/// A field of `CLKSEL_CON<con>`: a mux or a divider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClkSelField {
    pub unit: CruUnit,
    pub con: u16,
    pub shift: u8,
    pub width: u8,
}

/// The CRU and PMUCRU of one SoC.
pub struct Cru<M: MmioSpace> {
    mmio: M,
    cru: u64,
    pmucru: u64,
}

impl<M: MmioSpace> Cru<M> {
    pub fn new(mmio: M) -> Self {
        Self { mmio, cru: CRU_BASE, pmucru: PMUCRU_BASE }
    }

    fn reg(&self, unit: CruUnit, kind: u8, con: u16) -> SocResult<u64> {
        // kind: 0 = select, 1 = gate, 2 = reset.
        let (base, off, count) = match (unit, kind) {
            (CruUnit::Cru, 0) => (self.cru, CRU_CLKSEL_CON0, CRU_CLKSEL_COUNT),
            (CruUnit::Cru, 1) => (self.cru, CRU_CLKGATE_CON0, CRU_CLKGATE_COUNT),
            (CruUnit::Cru, _) => (self.cru, CRU_SOFTRST_CON0, CRU_SOFTRST_COUNT),
            (CruUnit::PmuCru, 0) => (self.pmucru, PMUCRU_CLKSEL_CON0, PMUCRU_CLKSEL_COUNT),
            (CruUnit::PmuCru, 1) => (self.pmucru, PMUCRU_CLKGATE_CON0, PMUCRU_CLKGATE_COUNT),
            (CruUnit::PmuCru, _) => (self.pmucru, PMUCRU_SOFTRST_CON0, PMUCRU_SOFTRST_COUNT),
        };
        if con >= count {
            return Err(SocError::InvalidArg);
        }
        Ok(base + off + u64::from(con) * 4)
    }

    /// Ungates (starts) a clock.
    pub fn clk_enable(&self, gate: GateBit) -> SocResult<()> {
        let bit = 1u16.checked_shl(u32::from(gate.bit)).filter(|_| gate.bit < 16).ok_or(SocError::InvalidArg)?;
        let reg = self.reg(gate.unit, 1, gate.con)?;
        self.mmio.write32(reg, hiword(bit, 0));
        Ok(())
    }

    /// Gates (stops) a clock.
    pub fn clk_disable(&self, gate: GateBit) -> SocResult<()> {
        let bit = 1u16.checked_shl(u32::from(gate.bit)).filter(|_| gate.bit < 16).ok_or(SocError::InvalidArg)?;
        let reg = self.reg(gate.unit, 1, gate.con)?;
        self.mmio.write32(reg, hiword(bit, bit));
        Ok(())
    }

    pub fn clk_is_enabled(&self, gate: GateBit) -> SocResult<bool> {
        let reg = self.reg(gate.unit, 1, gate.con)?;
        Ok(self.mmio.read32(reg) & (1 << gate.bit) == 0)
    }

    pub fn reset_assert(&self, rst: ResetBit) -> SocResult<()> {
        let bit = 1u16.checked_shl(u32::from(rst.bit)).filter(|_| rst.bit < 16).ok_or(SocError::InvalidArg)?;
        self.mmio.write32(self.reg(rst.unit, 2, rst.con)?, hiword(bit, bit));
        Ok(())
    }

    pub fn reset_deassert(&self, rst: ResetBit) -> SocResult<()> {
        let bit = 1u16.checked_shl(u32::from(rst.bit)).filter(|_| rst.bit < 16).ok_or(SocError::InvalidArg)?;
        self.mmio.write32(self.reg(rst.unit, 2, rst.con)?, hiword(bit, 0));
        Ok(())
    }

    /// Holds a block in reset for `hold_us`, then releases it.
    pub fn reset_pulse(&self, rst: ResetBit, hold_us: u64) -> SocResult<()> {
        self.reset_assert(rst)?;
        self.mmio.delay_us(hold_us);
        self.reset_deassert(rst)
    }

    /// Writes `value` into a clock-select field (a mux input or a divider minus one).
    pub fn clksel_write(&self, field: ClkSelField, value: u16) -> SocResult<()> {
        if field.width == 0 || u32::from(field.shift) + u32::from(field.width) > 16 {
            return Err(SocError::InvalidArg);
        }
        let max = ((1u32 << field.width) - 1) as u16;
        if value > max {
            return Err(SocError::InvalidArg);
        }
        let mask = max << field.shift;
        self.mmio.write32(self.reg(field.unit, 0, field.con)?, hiword(mask, value << field.shift));
        Ok(())
    }

    pub fn clksel_read(&self, field: ClkSelField) -> SocResult<u16> {
        if field.width == 0 || u32::from(field.shift) + u32::from(field.width) > 16 {
            return Err(SocError::InvalidArg);
        }
        let v = self.mmio.read32(self.reg(field.unit, 0, field.con)?);
        Ok(((v >> field.shift) & ((1 << field.width) - 1)) as u16)
    }

    /// Sets a mux to `parent` and the divider after it so the output is at most `target_hz`
    /// from `parent_hz`. Returns the rate reached.
    pub fn set_mux_div(&self, mux: ClkSelField, parent: u16, div: ClkSelField, parent_hz: u64, target_hz: u64) -> SocResult<u64> {
        if target_hz == 0 || parent_hz == 0 {
            return Err(SocError::InvalidArg);
        }
        let n = parent_hz.div_ceil(target_hz).max(1);
        let max = 1u64 << div.width;
        if n > max {
            return Err(SocError::InvalidArg);
        }
        // Divider first: the mux then never switches to a rate faster than the target.
        self.clksel_write(div, (n - 1) as u16)?;
        self.clksel_write(mux, parent)?;
        Ok(parent_hz / n)
    }
}

/// A pin's function (`0` = GPIO, `1..=3` = the alternate functions of the TRM's table).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinFunc(pub u8);
pub const FUNC_GPIO: PinFunc = PinFunc(0);

/// Pull of a pin as the RK3399 GRF encodes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pull {
    None = 0,
    Up = 1,
    Down = 2,
    /// Bus-hold ("repeater").
    Keeper = 3,
}

/// IO voltage domains with a software select (bit set = 1.8 V, clear = 3.0/3.3 V).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoDomain {
    Bt656,
    Audio,
    /// `vccio_sd`: the SD card's IO rail (3.3 V for a card at power-up).
    Sdmmc,
    Gpio1830,
    /// `vcc_3v0` of the PMU domain (GPIO0/GPIO1).
    Pmu1830,
}

impl IoDomain {
    fn reg_bit(self) -> (u64, u64, u8) {
        match self {
            Self::Bt656 => (GRF_BASE, GRF_IO_VSEL, 0),
            Self::Audio => (GRF_BASE, GRF_IO_VSEL, 1),
            Self::Sdmmc => (GRF_BASE, GRF_IO_VSEL, 2),
            Self::Gpio1830 => (GRF_BASE, GRF_IO_VSEL, 3),
            Self::Pmu1830 => (PMUGRF_BASE, PMUGRF_SOC_CON0, 9),
        }
    }
}

/// The GRF and PMUGRF.
pub struct Grf<M: MmioSpace> {
    mmio: M,
}

impl<M: MmioSpace> Grf<M> {
    pub fn new(mmio: M) -> Self {
        Self { mmio }
    }

    /// The register and bit shift of `bank`/`pin`'s 2-bit field in an IOMUX (`pull` false) or
    /// pull (`pull` true) register.
    pub fn field(bank: u8, pin: u8, pull: bool) -> SocResult<(u64, u8)> {
        if bank > 4 || pin > 31 {
            return Err(SocError::InvalidArg);
        }
        let group = u64::from(pin / 8);
        let shift = (pin % 8) * 2;
        let reg = if bank <= 1 {
            PMUGRF_BASE + if pull { PMUGRF_GPIO0A_P } else { PMUGRF_GPIO0A_IOMUX } + u64::from(bank) * 0x10 + group * 4
        } else {
            GRF_BASE + if pull { GRF_GPIO2A_P } else { GRF_GPIO2A_IOMUX } + u64::from(bank - 2) * 0x10 + group * 4
        };
        Ok((reg, shift))
    }

    pub fn set_iomux(&self, bank: u8, pin: u8, func: PinFunc) -> SocResult<()> {
        if func.0 > 3 {
            return Err(SocError::InvalidArg);
        }
        let (reg, shift) = Self::field(bank, pin, false)?;
        self.mmio.write32(reg, hiword(0b11 << shift, u16::from(func.0) << shift));
        Ok(())
    }

    pub fn iomux(&self, bank: u8, pin: u8) -> SocResult<PinFunc> {
        let (reg, shift) = Self::field(bank, pin, false)?;
        Ok(PinFunc(((self.mmio.read32(reg) >> shift) & 0b11) as u8))
    }

    pub fn set_pull(&self, bank: u8, pin: u8, pull: Pull) -> SocResult<()> {
        let (reg, shift) = Self::field(bank, pin, true)?;
        self.mmio.write32(reg, hiword(0b11 << shift, (pull as u16) << shift));
        Ok(())
    }

    /// Selects a domain's IO voltage: `true` = 1.8 V. The rail must already be at that voltage
    /// (or about to be): the pads are damaged when the select says 1.8 V on a 3.3 V rail.
    pub fn set_io_domain_1v8(&self, domain: IoDomain, is_1v8: bool) {
        let (base, off, bit) = domain.reg_bit();
        let mask = 1u16 << bit;
        self.mmio.write32(base + off, hiword(mask, if is_1v8 { mask } else { 0 }));
    }

    pub fn io_domain_is_1v8(&self, domain: IoDomain) -> bool {
        let (base, off, bit) = domain.reg_bit();
        self.mmio.read32(base + off) & (1 << bit) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmio::MockMmio;

    fn mock() -> MockMmio {
        let m = MockMmio::new();
        m.hiword_range(CRU_BASE, 0x1000);
        m.hiword_range(PMUCRU_BASE, 0x1000);
        m.hiword_range(GRF_BASE, 0x1_0000);
        m.hiword_range(PMUGRF_BASE, 0x1000);
        m
    }

    #[test]
    fn cru_gates_resets_and_clock_selects_use_hiword_writes() {
        assert_eq!(hiword(0x0010, 0x0010), 0x0010_0010);
        assert_eq!(hiword(0x0010, 0xFFFF), 0x0010_0010, "value bits outside the mask are dropped");
        assert_eq!(hiword(0xFFFF, 0), 0xFFFF_0000);

        let m = mock();
        let cru = Cru::new(&m);
        let gate = GateBit { unit: CruUnit::Cru, con: 9, bit: 3 };
        m.set(CRU_BASE + 0x300 + 9 * 4, 0xFFFF);
        cru.clk_enable(gate).unwrap();
        assert_eq!(m.writes_to(CRU_BASE + 0x324), [0x0008_0000], "ungate = mask bit 3, value 0");
        assert_eq!(m.get(CRU_BASE + 0x324), 0xFFF7, "only bit 3 changed");
        assert!(cru.clk_is_enabled(gate).unwrap());
        cru.clk_disable(gate).unwrap();
        assert!(!cru.clk_is_enabled(gate).unwrap(), "gated again");

        let rst = ResetBit { unit: CruUnit::Cru, con: 20, bit: 15 };
        cru.reset_pulse(rst, 10).unwrap();
        assert_eq!(m.writes_to(CRU_BASE + 0x400 + 20 * 4), [0x8000_8000, 0x8000_0000], "assert then deassert");
        assert!(m.now_us() >= 10, "the reset was held");
        assert_eq!(cru.reset_assert(ResetBit { unit: CruUnit::Cru, con: 21, bit: 0 }), Err(SocError::InvalidArg), "SOFTRST_CON21 does not exist");
        assert_eq!(cru.clk_enable(GateBit { unit: CruUnit::Cru, con: 0, bit: 16 }), Err(SocError::InvalidArg), "bit 16 is outside a hiword register");

        let pmu_gate = GateBit { unit: CruUnit::PmuCru, con: 1, bit: 4 };
        cru.clk_enable(pmu_gate).unwrap();
        assert_eq!(m.writes_to(PMUCRU_BASE + 0x104), [0x0010_0000], "PMUCRU gate register");
        cru.reset_deassert(ResetBit { unit: CruUnit::PmuCru, con: 1, bit: 2 }).unwrap();
        assert_eq!(m.writes_to(PMUCRU_BASE + 0x114), [0x0004_0000], "PMUCRU reset register");

        // A divider of 5 bits at 8, a mux of 2 bits at 14 in CLKSEL_CON20.
        let div = ClkSelField { unit: CruUnit::Cru, con: 20, shift: 8, width: 5 };
        let mux = ClkSelField { unit: CruUnit::Cru, con: 20, shift: 14, width: 2 };
        let hz = cru.set_mux_div(mux, 1, div, 1_000_000_000, 150_000_000).unwrap();
        assert_eq!(hz, 142_857_142, "1 GHz / 7 is the fastest rate at or below 150 MHz");
        assert_eq!(cru.clksel_read(div).unwrap(), 6, "divider field holds n - 1");
        assert_eq!(cru.clksel_read(mux).unwrap(), 1, "mux field");
        assert_eq!(m.writes_to(CRU_BASE + 0x100 + 20 * 4), [hiword(0x1F00, 6 << 8), hiword(0xC000, 1 << 14)], "divider before mux");
        assert_eq!(cru.set_mux_div(mux, 1, div, 1_000_000_000, 1_000_000), Err(SocError::InvalidArg), "a divide of 1000 does not fit 5 bits");
        assert_eq!(cru.clksel_write(div, 32), Err(SocError::InvalidArg), "value wider than the field");
    }

    #[test]
    fn grf_iomux_pull_and_io_domains() {
        let m = mock();
        let grf = Grf::new(&m);
        // GPIO4_A5 (fan): GRF bank 4, group A, pin 5.
        assert_eq!(Grf::<&MockMmio>::field(4, 5, false).unwrap(), (GRF_BASE + 0xE020, 10), "GPIO4A IOMUX");
        assert_eq!(Grf::<&MockMmio>::field(4, 5, true).unwrap(), (GRF_BASE + 0xE060, 10), "GPIO4A pull");
        // GPIO0_A6 (PLL LE) and GPIO1_C2 (backlight): PMUGRF.
        assert_eq!(Grf::<&MockMmio>::field(0, 6, false).unwrap(), (PMUGRF_BASE, 12), "GPIO0A IOMUX");
        assert_eq!(Grf::<&MockMmio>::field(1, 18, false).unwrap(), (PMUGRF_BASE + 0x18, 4), "GPIO1C IOMUX");
        assert_eq!(Grf::<&MockMmio>::field(2, 23, true).unwrap(), (GRF_BASE + 0xE048, 14), "GPIO2C pull");
        assert!(Grf::<&MockMmio>::field(5, 0, false).is_err(), "bank 5 does not exist");

        m.set(GRF_BASE + 0xE020, 0xFFFF);
        grf.set_iomux(4, 5, FUNC_GPIO).unwrap();
        assert_eq!(m.get(GRF_BASE + 0xE020), 0xF3FF, "pin 5's two bits cleared");
        assert_eq!(grf.iomux(4, 5).unwrap(), FUNC_GPIO);
        grf.set_iomux(4, 5, PinFunc(2)).unwrap();
        assert_eq!(grf.iomux(4, 5).unwrap(), PinFunc(2));
        assert_eq!(grf.set_iomux(4, 5, PinFunc(4)), Err(SocError::InvalidArg), "functions are 2 bits");
        grf.set_pull(2, 23, Pull::Up).unwrap();
        assert_eq!(m.writes_to(GRF_BASE + 0xE048), [hiword(0b11 << 14, 1 << 14)], "pull-up on GPIO2_C7");

        grf.set_io_domain_1v8(IoDomain::Sdmmc, false);
        assert!(!grf.io_domain_is_1v8(IoDomain::Sdmmc), "SD IO at 3.3 V");
        grf.set_io_domain_1v8(IoDomain::Gpio1830, true);
        assert_eq!(m.get(GRF_BASE + GRF_IO_VSEL), 0b1000, "gpio1830 bit 3");
        grf.set_io_domain_1v8(IoDomain::Pmu1830, true);
        assert_eq!(m.writes_to(PMUGRF_BASE + PMUGRF_SOC_CON0), [hiword(1 << 9, 1 << 9)], "PMU domain bit 9");
    }
}
