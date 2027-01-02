//! Clock gates, soft resets, clock selects and the PIPE power domain, from
//! rk3566.rk3566-soc-io-map "Clocks, resets and power".
//!
//! Bits [31:16] of a write select which of bits [15:0] it changes, so no register here is read
//! back to be changed and no lock is needed.
#![forbid(unsafe_code)]

use makepad_os_rk3399_soc::{dwmmc::HighSpeedClock, mmio::{poll_until, MmioSpace}, SocError, SocResult};

pub const CRU: u64 = 0xfdd2_0000;
pub const PMU_CRU: u64 = 0xfdd0_0000;
pub const PMU: u64 = 0xfdd9_0000;

pub const XIN24M_HZ: u64 = 24_000_000;
pub const USB480M_HZ: u64 = 480_000_000;
/// As the loader and the stock system run it.
pub const GPLL_HZ: u32 = 1_188_000_000;
/// The GPLL over 3, times 4 over 99, is 16 MHz exactly. The fraction gets 396 MHz.
const GPLL_16M_DIV: u8 = 3;
const GPLL_16M: u32 = 4 << 16 | 99;

const BUS_IDLE_ACK: u64 = PMU + 0x60;
const BUS_IDLE_STATE: u64 = PMU + 0x68;
const POWER_STATE: u64 = PMU + 0x98;
const POWER_GATE: u64 = PMU + 0xa0;
const PIPE_POWER: u32 = 1 << 8;
const PIPE_IDLE: u32 = 1 << 11;
const USB2_IDLE: u32 = 1 << 14;
/// How long a bus may take to leave its idle state.
const IDLE_TIMEOUT_US: u64 = 1_000;
const RESET_US: u64 = 10;

/// The write that sets the `mask` bits of a write-masked register to `value` and no others.
pub const fn hiword(mask: u32, value: u32) -> u32 {
    assert!(mask <= 0xffff && value & !mask == 0);
    mask << 16 | value
}

/// Bits of one write-masked register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bits {
    pub reg: u64,
    pub mask: u32,
}

const fn bits(reg: u64, mask: u32) -> Option<Bits> { Some(Bits { reg, mask }) }

/// A peripheral with its own gates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Block {
    /// 1 to 5, 7 and 9.
    Uart(u8),
    /// 0 to 5.
    I2c(u8),
    /// 0 the microSD slot, 1 the Wi-Fi SDIO.
    Sdmmc(u8),
    /// 0 to 4.
    Gpio(u8),
    /// 0 the OTG controller, 1 the host controller.
    Usb3(u8),
    /// The USB 2.0 PHY of both USB3 ports: its 24 MHz reference and its control registers.
    Usb3Phy,
    Usb2Hosts,
    Watchdog,
    /// The third PWM block: PWM8 to PWM11.
    Pwm2,
    /// The temperature converter. Its resets go with that of its analogue part, in `thermal_fan`.
    Tsadc,
    /// The head camera's input clock, out on GPIO4_C0.
    CameraClock,
}

/// The gates a block runs on, its own first, and its resets: bus and function together.
struct Lines {
    gates: [Option<Bits>; 2],
    resets: Option<Bits>,
}

impl Block {
    fn lines(self) -> SocResult<Lines> {
        let on = |gates, resets| Ok(Lines { gates, resets });
        match self {
            // Bus clock, divided clock and output of each UART. `set_uart_clock` opens the fractional divider,
            // bit 2, for the one clock that needs it.
            Self::Uart(1) => on([bits(CRU + 0x36c, 0b1011 << 12), None], bits(CRU + 0x460, 0b11 << 10)),
            Self::Uart(n @ 2..=5) => on([bits(CRU + 0x370, 0b1011 << (4 * (n - 2))), None], bits(CRU + 0x464, 0b11 << (2 * (n - 2)))),
            Self::Uart(7) => on([bits(CRU + 0x374, 0b1011 << 4), None], bits(CRU + 0x464, 0b11 << 10)),
            Self::Uart(9) => on([bits(CRU + 0x374, 0b1011 << 12), None], bits(CRU + 0x464, 0b11 << 14)),
            Self::I2c(0) => on([bits(PMU_CRU + 0x184, 0b11), None], bits(PMU_CRU + 0x200, 0b11 << 3)),
            // I2C1 to I2C5 share a parent clock.
            Self::I2c(n @ 1..=5) => on([bits(CRU + 0x378, 0b11 << (2 * (n - 1))), bits(CRU + 0x380, 1 << 10)], bits(CRU + 0x458, 0b11 << (2 * n))),
            Self::Sdmmc(n @ 0..=1) => on([bits(CRU + 0x33c, 0b11 << (2 * n)), None], bits(CRU + 0x434, 0b11 << (3 + 2 * n))),
            Self::Gpio(0) => on([bits(PMU_CRU + 0x184, 0b11 << 9), None], bits(PMU_CRU + 0x200, 0b11 << 9)),
            Self::Gpio(n @ 1..=4) => on([bits(CRU + 0x37c, 0b11 << (2 * n)), None], None),
            // The controller, then the PIPE bus and its GRF, which both controllers need.
            Self::Usb3(n @ 0..=1) => on([bits(CRU + 0x328, 0xf << (8 + 4 * n)), bits(CRU + 0x328, 0x8f)], bits(CRU + 0x424, 1 << (4 + n))),
            Self::Usb3Phy => on([bits(CRU + 0x388, 1 << 7), bits(PMU_CRU + 0x188, 1 << 1)], None),
            Self::Usb2Hosts => on([bits(CRU + 0x340, 0xf07f), None], bits(CRU + 0x438, 0x3ff)),
            Self::Watchdog => on([bits(CRU + 0x368, 0b11 << 13), None], None),
            Self::Pwm2 => on([bits(CRU + 0x37c, 0b11 << 13), None], bits(CRU + 0x45c, 0b11 << 2)),
            Self::Tsadc => on([bits(CRU + 0x368, 0b111 << 4), None], bits(CRU + 0x460, 0b11 << 1)),
            Self::CameraClock => on([bits(CRU + 0x34c, 1 << 8), None], None),
            _ => Err(SocError::InvalidArg),
        }
    }
}

/// The input clock of a UART.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UartClock {
    /// The crystal, which is the reset state.
    Xin24m,
    /// The USB PHY's 480 MHz over 1 to 128. It runs only while that PHY's PLL does.
    Usb480m { div: u8 },
    /// The GPLL over 1 to 128, for a board whose USB PHY's PLL stands still.
    Gpll { div: u8 },
    /// 16 MHz from the GPLL by both dividers, the fractional one last.
    Gpll16m,
}

impl UartClock {
    /// The clock that reaches `baud` within tolerance, the crystal first. High servo rates
    /// (1, 2, 3 Mbaud) step up to an exact integer divide of the 480 MHz USB PHY PLL.
    pub fn for_baud(baud: u64) -> SocResult<Self> {
        if baud == 0 { return Err(SocError::InvalidArg); }
        if makepad_os_rk3399_soc::uart::divisor(XIN24M_HZ, baud).is_ok() { return Ok(Self::Xin24m); }
        let sixteen = baud.checked_mul(16).ok_or(SocError::InvalidArg)?;
        match USB480M_HZ / sixteen {
            div @ 1..=128 if USB480M_HZ % sixteen == 0 => Ok(Self::Usb480m { div: div as u8 }),
            _ => Err(SocError::InvalidArg),
        }
    }

    /// The clock of the MicroDuck's servo bus. Its USB PHY's PLL stands still as the loader leaves it, so 1 Mbaud
    /// comes from the GPLL, 0.34% fast. rk3566.rk3566-soc-io-map "UART".
    pub fn for_servo_baud(baud: u64) -> SocResult<Self> {
        if baud == 1_000_000 { Ok(Self::Gpll { div: 37 }) } else { Self::for_baud(baud) }
    }

    pub fn hz(self) -> u64 {
        match self {
            Self::Xin24m => XIN24M_HZ,
            Self::Usb480m { div } => USB480M_HZ / u64::from(div.max(1)),
            Self::Gpll { div } => u64::from(GPLL_HZ) / u64::from(div.max(1)),
            Self::Gpll16m => u64::from(GPLL_HZ) / u64::from(GPLL_16M_DIV) * u64::from(GPLL_16M >> 16) / u64::from(GPLL_16M & 0xffff),
        }
    }
}

/// How a UART's input clock is set up: its selector, its fraction and its four gates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UartClockSetting {
    select: u32,
    fraction: u32,
    gates: u32,
}

/// The six rates of the SD controllers' clock source, by their selector.
const SDMMC_SOURCE_HZ: [u64; 6] = [24_000_000, 400_000_000, 300_000_000, 100_000_000, 50_000_000, 750_000];

pub struct Cru<M: MmioSpace> {
    io: M,
}

impl<M: MmioSpace> Cru<M> {
    pub const fn new(io: M) -> Self { Self { io } }

    fn set(&self, b: Bits, value: u32) { self.io.write32(b.reg, hiword(b.mask, value)); }

    /// Whether every clock of `block` runs. Reads the clock controller only.
    pub fn is_enabled(&self, block: Block) -> SocResult<bool> {
        Ok(block.lines()?.gates.into_iter().flatten().all(|b| self.io.read32(b.reg) & b.mask == 0))
    }

    /// Whether `block` is held in reset, on its bus or its function side. Only reads.
    pub fn is_held(&self, block: Block) -> SocResult<bool> {
        let b = block.lines()?.resets.ok_or(SocError::InvalidArg)?;
        Ok(self.io.read32(b.reg) & b.mask != 0)
    }

    /// Whether the registers of `block` may be read: its clocks run and no reset is held. Only reads.
    pub fn is_running(&self, block: Block) -> bool { self.is_enabled(block) == Ok(true) && self.is_held(block) == Ok(false) }

    /// Whether the eMMC controller may be touched: its five clocks and its bus run, and neither is
    /// held in reset. Only reads. The loader's setup stays, so it is no [`Block`].
    pub fn is_emmc_running(&self) -> bool {
        const STOPS: [(u64, u32); 4] = [(0x320, 0xf << 7), (0x324, 0x1f << 5), (0x418, 0b11), (0x41c, 0x1f << 5)];
        STOPS.into_iter().all(|(reg, mask)| self.io.read32(CRU + reg) & mask == 0)
    }

    /// Opens the gates of `block`, the shared ones first. A USB block whose power domain is off
    /// or whose bus is idle is refused before anything is written.
    pub fn enable(&self, block: Block) -> SocResult<()> {
        let lines = block.lines()?;
        self.check_power(block)?;
        for b in lines.gates.into_iter().rev().flatten() { self.set(b, 0); }
        Ok(())
    }

    /// Resets `block`, its bus and function sides together. The console's UART and the temperature
    /// converter keep the loader's setup and are refused.
    pub fn reset(&self, block: Block) -> SocResult<()> {
        if matches!(block, Block::Uart(2) | Block::Tsadc) { return Err(SocError::ReadOnly); }
        let b = block.lines()?.resets.ok_or(SocError::InvalidArg)?;
        self.check_power(block)?;
        self.set(b, b.mask);
        let held = self.io.try_delay_us(RESET_US);
        // Let go also if the clock stands still: a block left in reset would do nothing at all.
        self.set(b, 0);
        held.and_then(|()| self.io.try_delay_us(RESET_US))
    }

    fn check_power(&self, block: Block) -> SocResult<()> {
        match block {
            Block::Usb3(_) => self.check_pipe(),
            Block::Usb2Hosts => self.wait_bus_active(USB2_IDLE),
            _ => Ok(()),
        }
    }

    /// Whether USB3 and the PIPE PHYs may be touched: an access to a domain that is off can hang
    /// the bus. Only reads. The loader decides what is powered, and the PMU's gate register also
    /// holds CENTER, which must never go off.
    pub fn check_pipe(&self) -> SocResult<()> {
        if (self.io.read32(POWER_GATE) | self.io.read32(POWER_STATE)) & PIPE_POWER != 0 {
            return Err(SocError::NoDevice);
        }
        self.wait_bus_active(PIPE_IDLE)
    }

    fn wait_bus_active(&self, idle: u32) -> SocResult<()> {
        poll_until(&self.io, IDLE_TIMEOUT_US, || (self.io.read32(BUS_IDLE_ACK) | self.io.read32(BUS_IDLE_STATE)) & idle == 0)
    }

    fn uart_select(uart: u8) -> SocResult<u64> {
        match uart {
            1..=5 | 7 | 9 => Ok(CRU + 0x1d0 + 8 * u64::from(uart - 1)),
            _ => Err(SocError::InvalidArg),
        }
    }

    /// The raw selector of a UART's input clock. Only reads.
    pub fn uart_clock_select(&self, uart: u8) -> SocResult<u32> { Ok(self.io.read32(Self::uart_select(uart)?)) }

    /// The numerator [31:16] and denominator [15:0] of a UART's fractional divider. Only reads.
    pub fn uart_clock_fraction(&self, uart: u8) -> SocResult<u32> { Ok(self.io.read32(Self::uart_select(uart)? + 4)) }

    /// Selects a UART's input clock and returns its rate. Never the console's.
    pub fn set_uart_clock(&self, uart: u8, clock: UartClock) -> SocResult<u64> {
        if uart == 2 { return Err(SocError::ReadOnly); }
        let reg = Self::uart_select(uart)?;
        const OUTPUT: u32 = 3 << 12;
        let write = match clock {
            UartClock::Xin24m => hiword(OUTPUT, 2 << 12),
            UartClock::Usb480m { div: div @ 1..=128 } => hiword(OUTPUT | 3 << 8 | 0x7f, 2 << 8 | u32::from(div - 1)),
            UartClock::Gpll { div: div @ 1..=128 } => hiword(OUTPUT | 3 << 8 | 0x7f, u32::from(div - 1)),
            UartClock::Usb480m { .. } | UartClock::Gpll { .. } => return Err(SocError::InvalidArg),
            UartClock::Gpll16m => hiword(OUTPUT | 3 << 8 | 0x7f, 1 << 12 | u32::from(GPLL_16M_DIV - 1)),
        };
        if clock == UartClock::Gpll16m {
            // The only register here without a write mask.
            self.io.write32(reg + 4, GPLL_16M);
            let gates = Block::Uart(uart).lines()?.gates[0].ok_or(SocError::InvalidArg)?;
            self.set(Bits { mask: 1 << (gates.mask.trailing_zeros() + 2), ..gates }, 0);
        }
        self.io.write32(reg, write);
        Ok(clock.hz())
    }

    fn uart_gates(uart: u8) -> SocResult<Bits> {
        let gates = Block::Uart(uart).lines()?.gates[0].ok_or(SocError::InvalidArg)?;
        Ok(Bits { mask: 0xf << gates.mask.trailing_zeros(), ..gates })
    }

    /// What [`Self::restore_uart_clock`] brings back. Only reads.
    pub fn uart_clock_setting(&self, uart: u8) -> SocResult<UartClockSetting> {
        Ok(UartClockSetting { select: self.uart_clock_select(uart)?, fraction: self.uart_clock_fraction(uart)?, gates: self.io.read32(Self::uart_gates(uart)?.reg) })
    }

    /// Sets a UART's input clock and its gates as they were. Never the console's.
    pub fn restore_uart_clock(&self, uart: u8, was: UartClockSetting) -> SocResult<()> {
        if uart == 2 { return Err(SocError::ReadOnly); }
        const FIELDS: u32 = 3 << 12 | 3 << 8 | 0x7f;
        let (reg, gates) = (Self::uart_select(uart)?, Self::uart_gates(uart)?);
        self.io.write32(reg, hiword(FIELDS, was.select & FIELDS));
        self.io.write32(reg + 4, was.fraction);
        self.set(gates, was.gates & gates.mask);
        Ok(())
    }

    /// Runs I2C1 to I2C5 from the crystal. They share this selector.
    pub fn set_i2c_24m(&self) -> u64 {
        self.io.write32(CRU + 0x21c, hiword(3 << 8, 2 << 8));
        XIN24M_HZ
    }

    /// Runs the third PWM block from the crystal.
    pub fn set_pwm2_24m(&self) -> u64 {
        self.io.write32(CRU + 0x220, hiword(3 << 10, 1 << 10));
        XIN24M_HZ
    }

    /// Selects the crystal, undivided, as the head camera's input clock. Its gate stays as it is.
    pub fn set_camera_24m(&self) -> u64 {
        self.io.write32(CRU + 0x18c, hiword(0xff00, 2 << 14));
        XIN24M_HZ
    }

    /// Closes the gate of the head camera's input clock.
    pub fn stop_camera_clock(&self) { self.io.write32(CRU + 0x34c, hiword(1 << 8, 1 << 8)); }

    /// The divider of I2C0, 1 to 128. The PMIC is on that bus.
    pub fn set_i2c0_divider(&self, div: u8) -> SocResult<()> {
        if !(1..=128).contains(&div) { return Err(SocError::InvalidArg); }
        self.io.write32(PMU_CRU + 0x10c, hiword(0x7f, u32::from(div - 1)));
        Ok(())
    }

    /// Selects the clock source of SD controller `slot`, one of six rates, and returns the rate
    /// the controller is expected to see: half of it, which a board still has to confirm.
    pub fn set_sdmmc_source(&self, slot: u8, hz: u64) -> SocResult<u64> {
        let source = SDMMC_SOURCE_HZ.iter().position(|&s| s == hz).ok_or(SocError::InvalidArg)?;
        let shift = match slot { 0 => 8, 1 => 12, _ => return Err(SocError::InvalidArg) };
        self.io.write32(CRU + 0x178, hiword(7 << shift, (source as u32) << shift));
        Ok(hz / 2)
    }

    /// Closes both gates of SD controller `slot`, whose card then has no clock whatever the controller does, and
    /// reads them back. Nobody may touch its registers before the next [`Cru::enable`].
    pub fn stop_sdmmc(&self, slot: u8) -> SocResult<()> {
        let gates = Block::Sdmmc(slot).lines()?.gates[0].ok_or(SocError::InvalidArg)?;
        self.set(gates, gates.mask);
        if self.io.read32(gates.reg) & gates.mask == gates.mask { Ok(()) } else { Err(SocError::Io) }
    }

    /// The two phase registers of SD controller `slot`. Their fields are not specified yet, so
    /// they are only read.
    pub fn sdmmc_phases(&self, slot: u8) -> SocResult<[u32; 2]> {
        if slot > 2 { return Err(SocError::InvalidArg); }
        let base = CRU + 0x580 + 8 * u64::from(slot);
        Ok([self.io.read32(base), self.io.read32(base + 4)])
    }

    /// The USB 2.0 host bus: the `aclk` and `hclk` selectors and the `pclk` divider field.
    pub fn set_usb2_bus(&self, aclk: u8, hclk: u8, pclk_div: u8) -> SocResult<()> {
        if aclk > 3 || hclk > 3 || pclk_div > 15 { return Err(SocError::InvalidArg); }
        self.io.write32(CRU + 0x180, hiword(0xff, u32::from(aclk) | u32::from(hclk) << 2 | u32::from(pclk_div) << 4));
        Ok(())
    }
}

/// High speed on the microSD slot, from the 100 MHz source. The phases keep their reset values until a card has been tuned on the board.
pub struct SdSlotClock<'a, M: MmioSpace>(pub &'a Cru<M>);

impl<M: MmioSpace> HighSpeedClock for SdSlotClock<'_, M> {
    fn set_high_speed(&self) -> SocResult<u64> {
        self.0.set_sdmmc_source(0, 100_000_000)
    }
}
