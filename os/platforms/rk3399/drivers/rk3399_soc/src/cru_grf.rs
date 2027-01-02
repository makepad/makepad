//! Clock and reset unit (CRU, PMUCRU) and general register files (GRF, PMUGRF) of the RK3399.
//!
//! Almost every control register of these blocks takes a *hiword-mask* write: bits 31:16 say
//! which of bits 15:0 the write changes, so no read-modify-write (and no lock) is needed.
//!
//! * CRU / PMUCRU: clock gates (1 = gated, i.e. off), soft resets (1 = held in reset), clock
//!   selects (muxes and dividers).
//! * GRF / PMUGRF: pin function (IOMUX, 2 bits per pin), pull (2 bits per pin), IO voltage
//!   domains. GPIO0 and GPIO1 are in the PMU domain (PMUGRF), GPIO2..4 in the GRF.

use crate::mmio::{poll_until, MmioSpace};
use crate::{SocError, SocResult};

pub const XIN24M_HZ: u64 = 24_000_000;
pub const CRU_SDMMC_CON0: u64 = 0x580;
pub const CRU_SDMMC_CON1: u64 = 0x584;
pub const SDMMC_SCLK_HS_TARGET_HZ: u64 = 100_000_000;
pub const SDMMC_HS_DRV_DEGREE: u16 = 2; // 180 degrees at the DHO900 U-Boot handoff.
pub const SDMMC_SCLK_TARGET_HZ: u64 = 50_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SdmmcClock {
    pub mux: u8,
    pub div: u8,
    pub sclk_hz: u64,
    pub ciu_hz: u64,
}

pub fn sdmmc_clock_from_gpll(gpll_hz: u64, target_sclk_hz: u64) -> Option<SdmmcClock> {
    if gpll_hz == 0 || gpll_hz > 1_600_000_000 || target_sclk_hz == 0 { return None; }
    let n = gpll_hz.div_ceil(target_sclk_hz).clamp(1, 128);
    let sclk_hz = gpll_hz / n;
    Some(SdmmcClock { mux: 1, div: (n - 1) as u8, sclk_hz, ciu_hz: sclk_hz / 2 })
}

pub const fn sdmmc_clock_xin24m() -> SdmmcClock {
    SdmmcClock { mux: 5, div: 0, sclk_hz: XIN24M_HZ, ciu_hz: XIN24M_HZ / 2 }
}

/// Auxiliary `PLL_CON3` bits `[7:1] \ {3}` (never written by software; checked against live GPLL).
pub const PLL_CON3_AUX_MASK: u16 = 0x00F6;
pub const PLL_CON3_PWRDOWN: u16 = 1 << 0;
pub const PLL_CON3_DSMPD: u16 = 1 << 3;
pub const PLL_CON3_WORK_MODE_MASK: u16 = 0x0300;
pub const PLL_CON3_WORK_MODE_SHIFT: u32 = 8;
pub const PLL_CON0_FBDIV_MASK: u16 = 0x0FFF;
/// Exact writable fields of `PLL_CON1`: `[14:12]` POSTDIV2, `[10:8]` POSTDIV1, `[5:0]` REFDIV.
pub const PLL_CON1_MASK: u16 = 0x773F;
pub const PLL_CON2_LOCK: u32 = 1 << 31;
pub const PLL_CON2_FRAC_MASK: u32 = 0x00FF_FFFF;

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
/// `GLB_RST_ST`: the global resets since power-on (bits `[5:0]`); all clear after a power-on reset.
pub const CRU_GLB_RST_ST: u64 = 0x514;

/// What last reset the SoC, from `CRU_GLB_RST_ST`. A kexec does not touch it, so a kexec'd kernel
/// still sees the last hardware reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResetCause(pub u32);

impl ResetCause {
    const SOFTWARE: u32 = 0b00_0011;
    const THERMAL: u32 = 0b00_1100;
    const WATCHDOG: u32 = 0b11_0000;

    pub fn read<M: MmioSpace>(io: &M) -> Self {
        Self(io.read32(CRU_BASE + CRU_GLB_RST_ST) & (Self::SOFTWARE | Self::THERMAL | Self::WATCHDOG))
    }

    /// The most telling cause: a watchdog or thermal shutdown outranks a software reset.
    pub fn name(self) -> &'static str {
        if self.0 & Self::WATCHDOG != 0 {
            "watchdog"
        } else if self.0 & Self::THERMAL != 0 {
            "TSADC thermal shutdown"
        } else if self.0 & Self::SOFTWARE != 0 {
            "software global reset"
        } else {
            "power-on"
        }
    }
}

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

/// Supply the PCIe PM clock from xin24m and the PHY/core from the 600 MHz NPLL.
pub fn configure_pcie_clocks<M: MmioSpace>(io: &M) {
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 12 * 4, hiword(0x00e0, 0)); // core_cru, PM, PHY ref
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 20 * 4, hiword(0x000f, 0)); // PCIe bus clocks
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 31 * 4, hiword(1 << 3, 0)); // pclk_gpio2 for PERST#
    let cs17 = CRU_BASE + CRU_CLKSEL_CON0 + 17 * 4;
    io.write32(cs17, hiword(0x007f, 0));
    io.write32(cs17, hiword(0x0300, 0x0300));

    // Install /6 and /8 before selecting NPLL. Both writes preserve reserved bit 9.
    let cs18 = CRU_BASE + CRU_CLKSEL_CON0 + 18 * 4;
    io.write32(cs18, hiword(0xf87f, (5 << 11) | 7));
    io.delay_us(1);
    io.write32(cs18, hiword(0x0580, (1 << 10) | (1 << 7)));
    io.delay_us(1);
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

/// A PLL block in the RK3399 CRU or PMUCRU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PllId {
    Aplll,
    Apllb,
    /// The memory controller's. Firmware owns it: only ever read.
    Dpll,
    Cpll,
    Gpll,
    Npll,
    Ppll,
}

/// Integer-mode PLL divider parameters (`Fout = XIN24M * fbdiv / refdiv / postdiv1 / postdiv2`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PllParams {
    pub refdiv: u8,
    pub fbdiv: u16,
    pub postdiv1: u8,
    pub postdiv2: u8,
}

impl PllParams {
    pub const APLLL_1416M: Self = Self { refdiv: 1, fbdiv: 118, postdiv1: 2, postdiv2: 1 };
    pub const APLLB_1800M: Self = Self { refdiv: 1, fbdiv: 75, postdiv1: 1, postdiv2: 1 };
    pub const NPLL_600M: Self = Self { refdiv: 1, fbdiv: 100, postdiv1: 4, postdiv2: 1 };

    pub const fn vco_hz(self) -> u64 {
        if self.refdiv == 0 {
            return 0;
        }
        (XIN24M_HZ * self.fbdiv as u64) / self.refdiv as u64
    }

    pub const fn out_hz(self) -> u64 {
        let post = (self.postdiv1 as u64) * (self.postdiv2 as u64);
        if self.refdiv == 0 || post == 0 {
            return 0;
        }
        self.vco_hz() / post
    }

    pub const fn validate(self) -> SocResult<()> {
        if self.refdiv == 0 || self.refdiv > 63 {
            return Err(SocError::InvalidArg);
        }
        if self.fbdiv < 16 || self.fbdiv > 3200 {
            return Err(SocError::InvalidArg);
        }
        if self.postdiv1 == 0 || self.postdiv1 > 7 || self.postdiv2 == 0 || self.postdiv2 > 7 {
            return Err(SocError::InvalidArg);
        }
        let vco = self.vco_hz();
        if vco < 800_000_000 || vco > 3_200_000_000 {
            return Err(SocError::InvalidArg);
        }
        Ok(())
    }
}

/// Snapshot of a RK3399 PLL (`CON0..CON3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PllStatus {
    pub params: PllParams,
    pub locked: bool,
    pub work_mode: u8,
    pub dsmpd: bool,
    pub pwrdown: bool,
    pub frac: u32,
    pub con3_raw: u32,
    pub con3_aux: u16,
    pub hz: u64,
}

impl PllStatus {
    /// The output rate, in fractional mode too, where `hz` is 0: FRACDIV adds 24 bits below FBDIV.
    pub fn live_hz(&self) -> u64 {
        let post = u64::from(self.params.refdiv) * u64::from(self.params.postdiv1) * u64::from(self.params.postdiv2);
        if self.work_mode != 1 || self.pwrdown || self.dsmpd || post == 0 { return self.hz; }
        ((XIN24M_HZ * ((u64::from(self.params.fbdiv) << 24) | u64::from(self.frac))) >> 24) / post
    }
}

/// Where a bus or core clock comes from, read from its live clock select.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockSource {
    pub name: &'static str,
    /// The PLL it runs from, `"?"` for an input this decoder does not know.
    pub parent: &'static str,
    /// 0 when the parent's rate is unknown.
    pub hz: u64,
    /// The clock select as read, to check the decoding against.
    pub clksel: u32,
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

    pub fn mmio(&self) -> &M {
        &self.mmio
    }

    fn pll_base(&self, pll: PllId) -> u64 {
        match pll {
            PllId::Aplll => self.cru + 0x000,
            PllId::Apllb => self.cru + 0x020,
            PllId::Dpll => self.cru + 0x040,
            PllId::Cpll => self.cru + 0x060,
            PllId::Gpll => self.cru + 0x080,
            PllId::Npll => self.cru + 0x0A0,
            PllId::Ppll => self.pmucru + 0x000,
        }
    }

    /// Reads raw `PLL_CON0..CON3` registers for telemetry.
    pub fn pll_raw(&self, pll: PllId) -> [u32; 4] {
        let base = self.pll_base(pll);
        [
            self.mmio.read32(base),
            self.mmio.read32(base + 0x04),
            self.mmio.read32(base + 0x08),
            self.mmio.read32(base + 0x0C),
        ]
    }

    /// Reads and decodes a PLL's live `CON0..CON3` status.
    pub fn pll_status(&self, pll: PllId) -> PllStatus {
        let [con0, con1, con2, con3] = self.pll_raw(pll);
        let params = PllParams {
            fbdiv: (con0 & u32::from(PLL_CON0_FBDIV_MASK)) as u16,
            refdiv: (con1 & 0x003F) as u8,
            postdiv1: ((con1 >> 8) & 0x07) as u8,
            postdiv2: ((con1 >> 12) & 0x07) as u8,
        };
        let locked = (con2 & PLL_CON2_LOCK) != 0;
        let frac = con2 & PLL_CON2_FRAC_MASK;
        let pwrdown = (con3 & u32::from(PLL_CON3_PWRDOWN)) != 0;
        let dsmpd = (con3 & u32::from(PLL_CON3_DSMPD)) != 0;
        let work_mode = ((con3 >> PLL_CON3_WORK_MODE_SHIFT) & 0x03) as u8;
        let con3_aux = (con3 as u16) & PLL_CON3_AUX_MASK;
        let hz = match work_mode {
            0 => XIN24M_HZ,
            2 => 32_768,
            1 if !pwrdown && dsmpd => params.out_hz(),
            _ => 0,
        };
        PllStatus { params, locked, work_mode, dsmpd, pwrdown, frac, con3_raw: con3, con3_aux, hz }
    }

    /// The clocks of both CPU clusters, the memory controller, the cache-coherent interconnect
    /// and the GPU, decoded from `CLKSEL_CON0`, `CON2`, `CON6`, `CON5` and `CON13`. Reads only.
    pub fn clock_sources(&self) -> [ClockSource; 5] {
        use PllId::*;
        const CORE: &[(&str, PllId)] = &[("APLLL", Aplll), ("APLLB", Apllb), ("DPLL", Dpll), ("GPLL", Gpll)];
        const CCI: &[(&str, PllId)] = &[("CPLL", Cpll), ("GPLL", Gpll), ("NPLL", Npll)];
        const GPU: &[(&str, PllId)] = &[("PPLL", Ppll), ("CPLL", Cpll), ("GPLL", Gpll), ("NPLL", Npll)];
        // (name, select register, mux shift, mux mask, divider mask, mux inputs)
        [("a53", 0, 6, 3, 0x1f, CORE), ("a72", 2, 6, 3, 0x1f, CORE), ("ddr", 6, 4, 3, 7, CORE),
            ("cci", 5, 6, 3, 0x1f, CCI), ("gpu", 13, 5, 7, 0x1f, GPU)]
            .map(|(name, con, shift, mux, div, inputs): (_, u16, u32, u32, u32, &[(&'static str, PllId)])| {
                let clksel = self.clksel(con).unwrap_or(0);
                let (parent, hz) = inputs.get(((clksel >> shift) & mux) as usize)
                    .map_or(("?", 0), |&(parent, pll)| (parent, self.pll_status(pll).live_hz()));
                ClockSource { name, parent, hz: hz / u64::from((clksel & div) + 1), clksel }
            })
    }

    /// Reprograms `APLLL`, `APLLB`, or `NPLL` in integer mode while callers are parked safely.
    ///
    /// Never writes any auxiliary `PLL_CON3` bit in `PLL_CON3_AUX_MASK` (`0x00F6`).
    pub fn set_pll_integer(&self, pll: PllId, target: PllParams, lock_timeout_us: u64) -> SocResult<u64> {
        match pll {
            PllId::Aplll | PllId::Apllb | PllId::Npll => {}
            PllId::Dpll | PllId::Cpll | PllId::Gpll | PllId::Ppll => return Err(SocError::InvalidArg),
        }
        target.validate()?;

        let cur = self.pll_status(pll);
        if cur.params == target
            && cur.locked
            && cur.work_mode == 1
            && !cur.pwrdown
            && cur.dsmpd
            && cur.frac == 0
        {
            return Ok(target.out_hz());
        }

        let base = self.pll_base(pll);
        let (con0, con1, con2, con3) = (base, base + 0x04, base + 0x08, base + 0x0C);

        // 1. Enter slow mode (24 MHz) so consumers never see an unstable VCO.
        self.mmio.write32(con3, hiword(PLL_CON3_WORK_MODE_MASK, 0x0000));
        // 2. Assert PWRDOWN=1 before updating dividers so CON2[31] cannot report a stale lock.
        self.mmio.write32(con3, hiword(PLL_CON3_PWRDOWN, PLL_CON3_PWRDOWN));
        // 3. Select integer mode (DSMPD=1, bit 3); never touch bits in 0x00F6.
        self.mmio.write32(con3, hiword(PLL_CON3_DSMPD, PLL_CON3_DSMPD));
        // 4. Write FBDIV (CON0) and REFDIV/POSTDIV1/POSTDIV2 (CON1 mask 0x773F).
        self.mmio.write32(con0, hiword(PLL_CON0_FBDIV_MASK, target.fbdiv));
        let c1 = (u16::from(target.postdiv2) << 12)
            | (u16::from(target.postdiv1) << 8)
            | u16::from(target.refdiv);
        self.mmio.write32(con1, hiword(PLL_CON1_MASK, c1));
        // 5. Clear FRACDIV on plain 32-bit CON2 (not hiword), preserving [31:24].
        let c2 = self.mmio.read32(con2) & !PLL_CON2_FRAC_MASK;
        self.mmio.write32(con2, c2);
        // 6. Release PWRDOWN=0, wait 1 us, and poll CON2[31] for lock.
        self.mmio.write32(con3, hiword(PLL_CON3_PWRDOWN, 0x0000));
        self.mmio.delay_us(1);
        poll_until(&self.mmio, lock_timeout_us, || {
            self.mmio.read32(con2) & PLL_CON2_LOCK != 0
        })?;
        // 7. Return to normal PLL output mode.
        self.mmio.write32(con3, hiword(PLL_CON3_WORK_MODE_MASK, 0x0100));
        Ok(target.out_hz())
    }

    /// Reads a raw CRU `CLKSEL_CON<con>` register.
    pub fn clksel(&self, con: u16) -> SocResult<u32> {
        Ok(self.mmio.read32(self.reg(CruUnit::Cru, 0, con)?))
    }

    pub fn set_sdmmc_clock(&self, c: SdmmcClock) -> SocResult<()> {
        for (con, mask) in [(12, 1 << 13), (33, 3 << 8), (6, 1 << 1)] {
            self.clkgate_write_hiword(CruUnit::Cru, con, mask, 0)?;
        }
        // Switch parent and divisor together so fallback never feeds undivided GPLL to SDMMC.
        self.clksel_write_hiword(CruUnit::Cru, 16, 0x077F, (u16::from(c.mux) << 8) | u16::from(c.div))
    }

    pub fn set_sdmmc_hs_phases(&self) {
        self.mmio.write32(self.cru + CRU_SDMMC_CON0, hiword(0x0FFE, SDMMC_HS_DRV_DEGREE << 1));
        self.mmio.write32(self.cru + CRU_SDMMC_CON1, hiword(0x0FFE, 0));
    }

    pub fn set_sdmmc_default_phases(&self) {
        self.mmio.write32(self.cru + CRU_SDMMC_CON0, hiword(0x0FFE, 1 << 1));
        self.mmio.write32(self.cru + CRU_SDMMC_CON1, hiword(0x0FFE, 0));
    }

    /// Reads a raw CRU `CLKGATE_CON<con>` register.
    pub fn clkgate(&self, con: u16) -> SocResult<u32> {
        Ok(self.mmio.read32(self.reg(CruUnit::Cru, 1, con)?))
    }

    /// Writes a hiword-masked update to `CLKSEL_CON<con>`.
    pub fn clksel_write_hiword(&self, unit: CruUnit, con: u16, mask: u16, value: u16) -> SocResult<()> {
        self.mmio.write32(self.reg(unit, 0, con)?, hiword(mask, value));
        Ok(())
    }

    /// Writes a hiword-masked update to `CLKGATE_CON<con>`.
    pub fn clkgate_write_hiword(&self, unit: CruUnit, con: u16, mask: u16, value: u16) -> SocResult<()> {
        self.mmio.write32(self.reg(unit, 1, con)?, hiword(mask, value));
        Ok(())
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
    fn reset_cause_names_the_most_telling_global_reset() {
        let m = mock();
        for (raw, name) in [(0, "power-on"), (0x1, "software global reset"), (0x2, "software global reset"),
            (0x4, "TSADC thermal shutdown"), (0x9, "TSADC thermal shutdown"), (0x10, "watchdog"),
            (0x21, "watchdog"), (0xffff_ffc0, "power-on")] {
            m.set(CRU_BASE + CRU_GLB_RST_ST, raw);
            let cause = ResetCause::read(&m);
            assert_eq!(cause.0, raw & 0x3f);
            assert_eq!(cause.name(), name, "{raw:#x}");
        }
    }

    #[test]
    fn sdmmc_clock_from_gpll_picks_at_most_50mhz() {
        for hz in [24_000_000, 800_000_000, 594_000_000, 1_600_000_000] {
            let c = sdmmc_clock_from_gpll(hz, SDMMC_SCLK_TARGET_HZ).unwrap();
            assert!(c.sclk_hz <= SDMMC_SCLK_TARGET_HZ);
            assert_eq!(c.sclk_hz, hz / (u64::from(c.div) + 1));
            assert_eq!(c.ciu_hz, c.sclk_hz / 2);
            assert_eq!(c.mux, 1);
        }
        assert_eq!(sdmmc_clock_from_gpll(800_000_000, SDMMC_SCLK_TARGET_HZ).unwrap().ciu_hz, 25_000_000);
        for (hz, target) in [(0, 50_000_000), (1_600_000_001, 50_000_000), (800_000_000, 0)] {
            assert_eq!(sdmmc_clock_from_gpll(hz, target), None);
        }
        assert_eq!(sdmmc_clock_xin24m().ciu_hz, 12_000_000);
    }

    #[test]
    fn sdmmc_hs_clock_and_phases_match_uboot_handoff() {
        let m = mock();
        let cru = Cru::new(&m);
        let clk = sdmmc_clock_from_gpll(800_000_000, SDMMC_SCLK_HS_TARGET_HZ).unwrap();
        assert_eq!((clk.sclk_hz, clk.ciu_hz), (100_000_000, 50_000_000));
        cru.set_sdmmc_clock(clk).unwrap();
        cru.set_sdmmc_hs_phases();
        assert_eq!(m.writes_to(CRU_BASE + CRU_CLKSEL_CON0 + 16 * 4), [0x077F_0107]);
        assert_eq!(m.writes_to(CRU_BASE + CRU_SDMMC_CON0), [0x0FFE_0004]);
        assert_eq!(m.writes_to(CRU_BASE + CRU_SDMMC_CON1), [0x0FFE_0000]);
    }

    #[test]
    fn set_sdmmc_clock_writes_gates_atomic_mux_and_div_and_phases() {
        let m = MockMmio::new();
        let cru = Cru::new(&m);
        let gate = CRU_BASE + CRU_CLKGATE_CON0;
        let con16 = CRU_BASE + CRU_CLKSEL_CON0 + 16 * 4;
        m.hiword_range(con16, 4);
        m.set(con16, 0xF880);
        cru.set_sdmmc_clock(sdmmc_clock_from_gpll(800_000_000, SDMMC_SCLK_TARGET_HZ).unwrap()).unwrap();
        cru.set_sdmmc_default_phases();
        assert_eq!(m.writes(), [
            (gate + 12 * 4, 0x2000_0000), (gate + 33 * 4, 0x0300_0000), (gate + 6 * 4, 0x0002_0000),
            (con16, 0x077F_010F),
            (CRU_BASE + CRU_SDMMC_CON0, 0x0FFE_0002), (CRU_BASE + CRU_SDMMC_CON1, 0x0FFE_0000),
        ]);
        assert_eq!(m.get(con16), 0xF98F);
        m.clear_writes();
        cru.set_sdmmc_clock(sdmmc_clock_xin24m()).unwrap();
        assert_eq!(m.writes_to(con16), [0x077F_0500]);
        assert_eq!(m.get(con16), 0xFD80);
    }

    #[test]
    fn pcie_cold_boot_clocks_match_android_and_preserve_con18_bit9() {
        let m = mock();
        let gate = |n: u64| CRU_BASE + CRU_CLKGATE_CON0 + 4 * n;
        for n in [12, 20, 31] {
            m.set(gate(n), 0xffff);
        }
        let cs17 = CRU_BASE + CRU_CLKSEL_CON0 + 17 * 4;
        let cs18 = CRU_BASE + CRU_CLKSEL_CON0 + 18 * 4;
        m.set(cs17, 0);
        m.set(cs18, 0x0200);
        configure_pcie_clocks(&m);
        assert_eq!((m.get(gate(12)), m.get(gate(20)), m.get(gate(31))), (0xff1f, 0xfff0, 0xfff7));
        assert_eq!((m.get(cs17), m.get(cs18)), (0x0300, 0x2e87));
        assert_eq!(m.writes_to(cs17), [hiword(0x007f, 0), hiword(0x0300, 0x0300)]);
        assert_eq!(m.writes_to(cs18), [hiword(0xf87f, 0x2807), hiword(0x0580, 0x0480)]);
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
    fn clock_sources_decode_live_selects_without_writing() {
        let m = mock();
        // CON0..CON3: FBDIV, POSTDIV2/POSTDIV1/REFDIV, FRACDIV, mode.
        for (pll, regs) in [
            (0x000, [118, 0x1201, 0, 0x108]), // APLLL 1416 MHz
            (0x020, [75, 0x1101, 0, 0x108]),  // APLLB 1800 MHz
            (0x040, [66, 0x1201, 0x80_0000, 0x100]), // DPLL 66.5 * 24 / 2 = 798 MHz, fractional
            (0x080, [100, 0x1301, 0, 0x108]), // GPLL 800 MHz
            (0x0a0, [100, 0x1401, 0, 0x108]), // NPLL 600 MHz
        ] {
            for (i, v) in regs.into_iter().enumerate() { m.set(CRU_BASE + pll + 4 * i as u64, v); }
        }
        let con = |n: u64| CRU_BASE + CRU_CLKSEL_CON0 + 4 * n;
        for (n, v) in [(0, 0x0100), (2, 0x0040), (6, 0x0020), (5, 0x0041), (13, 0x8360)] { m.set(con(n), v); }
        let cru = Cru::new(&m);
        assert_eq!(cru.clock_sources().map(|c| (c.name, c.parent, c.hz, c.clksel)), [
            ("a53", "APLLL", 1_416_000_000, 0x0100), ("a72", "APLLB", 1_800_000_000, 0x0040),
            ("ddr", "DPLL", 798_000_000, 0x0020), ("cci", "GPLL", 400_000_000, 0x0041),
            ("gpu", "NPLL", 600_000_000, 0x8360),
        ]);
        assert_eq!(cru.pll_status(PllId::Dpll).hz, 0, "the integer-mode rate stays unknown");
        m.set(con(13), 0x00a0);
        m.set(con(5), 0x00c0);
        let [.., cci, gpu] = cru.clock_sources();
        assert_eq!([(cci.parent, cci.hz), (gpu.parent, gpu.hz)], [("?", 0); 2]);
        assert_eq!(cru.set_pll_integer(PllId::Dpll, PllParams::NPLL_600M, 100), Err(SocError::InvalidArg));
        assert!(m.writes().is_empty());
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

    #[test]
    fn pll_set_integer_enforces_pwrdown_con1_mask_plain_con2_and_aux_invariance() {
        use crate::mmio::{MockDevice, MockRegs};

        struct PllDev {
            lock_on_powerup: bool,
        }
        impl MockDevice for PllDev {
            fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
                // PLL_CON2 offsets are plain 32-bit registers (NOT hiword); bit 31 is RO PLL_LOCK.
                if addr >= CRU_BASE && addr < CRU_BASE + 0xE0 && (addr - CRU_BASE) % 0x20 == 0x08 {
                    let old_lock = regs.get(addr) & PLL_CON2_LOCK;
                    regs.set(addr, (v & !PLL_CON2_LOCK) | old_lock);
                    return true;
                }
                // Model PLL_CON3 PWRDOWN clearing/setting PLL_LOCK on CON2.
                if addr >= CRU_BASE && addr < CRU_BASE + 0xE0 && (addr - CRU_BASE) % 0x20 == 0x0C {
                    let mask = v >> 16;
                    let old = regs.get(addr);
                    let next = (old & !mask) | (v & mask & 0xFFFF);
                    regs.set(addr, next);
                    let con2 = addr - 4;
                    if (mask & u32::from(PLL_CON3_PWRDOWN)) != 0 {
                        if (next & u32::from(PLL_CON3_PWRDOWN)) != 0 {
                            regs.set(con2, regs.get(con2) & !PLL_CON2_LOCK);
                        } else if self.lock_on_powerup {
                            regs.set(con2, regs.get(con2) | PLL_CON2_LOCK);
                        }
                    }
                    return true;
                }
                false
            }
        }

        let m = MockMmio::with_device(PllDev { lock_on_powerup: true });
        m.hiword_range(CRU_BASE, 0x1000);
        m.hiword_range(PMUCRU_BASE, 0x1000);

        // Seed APLLL at 816 MHz (fbdiv=68, refdiv=1, postdiv1=2, postdiv2=1) with non-zero frac
        // and non-zero reserved bits in CON1 and aux bits in CON3 to verify preservation.
        m.set(CRU_BASE + 0x00, 68);
        m.set(CRU_BASE + 0x04, 0x88C0 | (1 << 12) | (2 << 8) | 1);
        m.set(CRU_BASE + 0x08, PLL_CON2_LOCK | 0x0012_3456);
        m.set(CRU_BASE + 0x0C, 0x0108 | 0x0020); // normal, dsmpd=1, aux bit 5 set

        let cru = Cru::new(&m);
        // Forbidden PLLs rejected before any writes.
        assert_eq!(cru.set_pll_integer(PllId::Cpll, PllParams::NPLL_600M, 100), Err(SocError::InvalidArg));
        assert_eq!(cru.set_pll_integer(PllId::Gpll, PllParams::NPLL_600M, 100), Err(SocError::InvalidArg));
        assert_eq!(cru.set_pll_integer(PllId::Ppll, PllParams::NPLL_600M, 100), Err(SocError::InvalidArg));
        assert!(m.writes().is_empty());

        // Invalid params rejected before any writes.
        assert_eq!(
            cru.set_pll_integer(PllId::Aplll, PllParams { refdiv: 0, fbdiv: 100, postdiv1: 1, postdiv2: 1 }, 100),
            Err(SocError::InvalidArg)
        );
        assert_eq!(
            cru.set_pll_integer(PllId::Aplll, PllParams { refdiv: 1, fbdiv: 20, postdiv1: 1, postdiv2: 1 }, 100),
            Err(SocError::InvalidArg),
            "VCO 480 MHz below 800 MHz floor"
        );
        assert!(m.writes().is_empty());

        // Retune APLLL to 1416 MHz.
        assert_eq!(cru.set_pll_integer(PllId::Aplll, PllParams::APLLL_1416M, 5_000), Ok(1_416_000_000));
        let writes = m.writes();
        let con0_idx = writes.iter().position(|&(a, _)| a == CRU_BASE + 0x00).unwrap();
        let con1_idx = writes.iter().position(|&(a, _)| a == CRU_BASE + 0x04).unwrap();
        let con2_idx = writes.iter().position(|&(a, _)| a == CRU_BASE + 0x08).unwrap();
        let pwr_dn_idx = writes.iter().position(|&(a, v)| a == CRU_BASE + 0x0C && v == hiword(PLL_CON3_PWRDOWN, PLL_CON3_PWRDOWN)).unwrap();
        let pwr_up_idx = writes.iter().position(|&(a, v)| a == CRU_BASE + 0x0C && v == hiword(PLL_CON3_PWRDOWN, 0)).unwrap();
        assert!(pwr_dn_idx < con0_idx && con0_idx < con1_idx && con1_idx < con2_idx && con2_idx < pwr_up_idx,
            "PWRDOWN=1 must precede CON0/1/2 writes and PWRDOWN=0 must follow them");

        // CON1 write uses exact 0x773F mask, preserving reserved bits [15], [11], [7:6].
        assert_eq!(m.writes_to(CRU_BASE + 0x04), [hiword(0x773F, (1 << 12) | (2 << 8) | 1)]);
        assert_eq!(m.get(CRU_BASE + 0x04) & !0x773F, 0x88C0, "CON1 reserved bits preserved");
        // Plain 32-bit CON2 cleared FRACDIV[23:0].
        assert_eq!(m.get(CRU_BASE + 0x08) & PLL_CON2_FRAC_MASK, 0);
        // CON3 never wrote any bit in PLL_CON3_AUX_MASK (0x00F6).
        for w in m.writes_to(CRU_BASE + 0x0C) {
            let mask = (w >> 16) as u16;
            assert_eq!(mask & PLL_CON3_AUX_MASK, 0, "must never write PLL_CON3_AUX_MASK bit: {:#010x}", w);
        }
        assert_eq!(cru.pll_status(PllId::Aplll).con3_aux, 0x0020);
        assert_eq!(cru.pll_status(PllId::Aplll).hz, 1_416_000_000);

        // Calling set_pll_integer again with the already-active matching target performs ZERO writes.
        m.clear_writes();
        assert_eq!(cru.set_pll_integer(PllId::Aplll, PllParams::APLLL_1416M, 5_000), Ok(1_416_000_000));
        assert!(m.writes().is_empty(), "already-locked matching PLL must not touch CON*");

        // Status decoding for slow/deep-slow/pwrdown/fractional modes.
        m.set(CRU_BASE + 0x0C, 0x0008); // work_mode = 0 (slow)
        assert_eq!(cru.pll_status(PllId::Aplll).hz, XIN24M_HZ);
        m.set(CRU_BASE + 0x0C, 0x0208); // work_mode = 2 (deep slow)
        assert_eq!(cru.pll_status(PllId::Aplll).hz, 32_768);
        m.set(CRU_BASE + 0x0C, 0x0109); // work_mode = 1, pwrdown = 1
        assert_eq!(cru.pll_status(PllId::Aplll).hz, 0);
        m.set(CRU_BASE + 0x0C, 0x0100); // work_mode = 1, dsmpd = 0 (fractional)
        assert_eq!(cru.pll_status(PllId::Aplll).hz, 0);
    }
}
