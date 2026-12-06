//! Thermal sensor ADC (TSADC) with its hardware over-temperature shutdown, the PWM block (LCD
//! backlight), the software-toggled beeper, and the DesignWare watchdog.

use crate::gpio::{dho900, Gpio};
use crate::mmio::MmioSpace;
use crate::{SocError, SocResult};

// --- TSADC ------------------------------------------------------------------------------------

pub const TSADC_BASE: u64 = 0xFF26_0000;
pub const TSADC_USER_CON: u64 = 0x00;
pub const TSADC_AUTO_CON: u64 = 0x04;
pub const TSADC_INT_EN: u64 = 0x08;
pub const TSADC_INT_PD: u64 = 0x0C;
pub const TSADC_DATA0: u64 = 0x20;
pub const TSADC_COMP0_INT: u64 = 0x30;
pub const TSADC_COMP0_SHUT: u64 = 0x40;
pub const TSADC_HIGHT_INT_DEBOUNCE: u64 = 0x60;
pub const TSADC_HIGHT_TSHUT_DEBOUNCE: u64 = 0x64;
pub const TSADC_AUTO_PERIOD: u64 = 0x68;
pub const TSADC_AUTO_PERIOD_HT: u64 = 0x6C;

pub const AUTO_EN: u32 = 1 << 0;
/// Codes rise with temperature.
pub const AUTO_Q_SEL: u32 = 1 << 1;
pub const fn auto_src_en(chan: u8) -> u32 {
    1 << (4 + chan)
}
/// The over-temperature output (`OTP_OUT`) is active high.
pub const AUTO_TSHUT_POLARITY_HIGH: u32 = 1 << 8;
pub const fn int_tshut_2gpio(chan: u8) -> u32 {
    1 << (4 + chan)
}
pub const fn int_tshut_2cru(chan: u8) -> u32 {
    1 << (8 + chan)
}
pub const TSADC_DATA_MASK: u32 = 0x3FF;
/// The TSADC's conversion clock.
pub const TSADC_CLK_HZ: u64 = 750_000;
pub const CHAN_CPU: u8 = 0;
pub const CHAN_GPU: u8 = 1;
/// The DHO900 shuts down in hardware at this temperature.
pub const SHUTDOWN_MC: i32 = 120_000;

/// RK3399 TSADC code against temperature in millidegrees, from the TRM's table: codes rise
/// about 1.7 per degree, 5 degrees apart, from -40 to 125 degrees.
pub const CODE_TABLE: [(u32, i32); 34] = [
    (402, -40_000),
    (410, -35_000),
    (419, -30_000),
    (427, -25_000),
    (436, -20_000),
    (444, -15_000),
    (453, -10_000),
    (461, -5_000),
    (470, 0),
    (478, 5_000),
    (487, 10_000),
    (496, 15_000),
    (504, 20_000),
    (513, 25_000),
    (521, 30_000),
    (530, 35_000),
    (538, 40_000),
    (547, 45_000),
    (555, 50_000),
    (564, 55_000),
    (573, 60_000),
    (581, 65_000),
    (590, 70_000),
    (599, 75_000),
    (607, 80_000),
    (616, 85_000),
    (624, 90_000),
    (633, 95_000),
    (642, 100_000),
    (650, 105_000),
    (659, 110_000),
    (668, 115_000),
    (677, 120_000),
    (685, 125_000),
];

/// The temperature a code stands for, interpolated; `None` outside the table.
pub fn code_to_mc(code: u32) -> Option<i32> {
    let code = code & TSADC_DATA_MASK;
    let i = CODE_TABLE.windows(2).position(|w| (w[0].0..=w[1].0).contains(&code))?;
    let ((c0, t0), (c1, t1)) = (CODE_TABLE[i], CODE_TABLE[i + 1]);
    Some(t0 + ((t1 - t0) as i64 * i64::from(code - c0) / i64::from(c1 - c0)) as i32)
}

/// The code at which a reading reaches `mc`, rounded down, so a comparator set to it fires at
/// or below the temperature asked (never above).
pub fn mc_to_code(mc: i32) -> Option<u32> {
    let i = CODE_TABLE.windows(2).position(|w| (w[0].1..=w[1].1).contains(&mc))?;
    let ((c0, t0), (c1, t1)) = (CODE_TABLE[i], CODE_TABLE[i + 1]);
    Some(c0 + ((i64::from(c1 - c0) * i64::from(mc - t0)) / i64::from(t1 - t0)) as u32)
}

/// What the hardware does on over-temperature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownMode {
    /// Resets the SoC through the CRU (works with no pin setup).
    Cru,
    /// Drives `OTP_OUT` to the PMIC (needs the pin's IOMUX).
    Gpio,
}

pub struct Tsadc<M: MmioSpace> {
    mmio: M,
    base: u64,
}

impl<M: MmioSpace> Tsadc<M> {
    pub fn new(mmio: M) -> Self {
        Self { mmio, base: TSADC_BASE }
    }

    fn w(&self, off: u64, v: u32) {
        self.mmio.write32(self.base + off, v)
    }

    /// Starts automatic conversions of `chans` and arms the hardware shutdown at `shutdown_mc`
    /// on each. The TSADC clock must run (its CRU gate open).
    pub fn arm_shutdown(&self, chans: &[u8], shutdown_mc: i32, mode: ShutdownMode) -> SocResult<u32> {
        let code = mc_to_code(shutdown_mc).ok_or(SocError::InvalidArg)?;
        if chans.is_empty() || chans.iter().any(|&c| c > 1) {
            return Err(SocError::InvalidArg);
        }
        self.w(TSADC_AUTO_CON, 0);
        self.w(TSADC_AUTO_PERIOD, (TSADC_CLK_HZ / 4) as u32); // every 250 ms
        self.w(TSADC_AUTO_PERIOD_HT, (TSADC_CLK_HZ / 20) as u32); // every 50 ms once hot
        self.w(TSADC_HIGHT_INT_DEBOUNCE, 4);
        self.w(TSADC_HIGHT_TSHUT_DEBOUNCE, 4);
        let mut int_en = 0;
        let mut auto = AUTO_Q_SEL | AUTO_TSHUT_POLARITY_HIGH;
        for &c in chans {
            self.w(TSADC_COMP0_SHUT + u64::from(c) * 4, code);
            int_en |= match mode {
                ShutdownMode::Cru => int_tshut_2cru(c),
                ShutdownMode::Gpio => int_tshut_2gpio(c),
            };
            auto |= auto_src_en(c);
        }
        self.w(TSADC_INT_PD, 0xFFFF_FFFF);
        self.w(TSADC_INT_EN, int_en);
        self.w(TSADC_AUTO_CON, auto);
        self.w(TSADC_AUTO_CON, auto | AUTO_EN);
        Ok(code)
    }

    /// The temperature of `chan` in millidegrees.
    pub fn read_mc(&self, chan: u8) -> SocResult<i32> {
        if chan > 1 {
            return Err(SocError::InvalidArg);
        }
        let code = self.mmio.read32(self.base + TSADC_DATA0 + u64::from(chan) * 4);
        code_to_mc(code).ok_or(SocError::Io)
    }
}

// --- PWM --------------------------------------------------------------------------------------

pub const PWM_BASE: u64 = 0xFF42_0000;
pub const PWM_CNT: u64 = 0x00;
pub const PWM_PERIOD: u64 = 0x04;
pub const PWM_DUTY: u64 = 0x08;
pub const PWM_CTRL: u64 = 0x0C;
pub const PWM_CHANNEL_STRIDE: u64 = 0x10;
pub const PWM_ENABLE: u32 = 1 << 0;
pub const PWM_CONTINUOUS: u32 = 1 << 1;
pub const PWM_DUTY_POSITIVE: u32 = 1 << 3;
pub const PWM_INACTIVE_POSITIVE: u32 = 1 << 4;
/// The DHO900 backlight: 25 us (40 kHz).
pub const BACKLIGHT_PERIOD_NS: u64 = 25_000;

pub struct Pwm<M: MmioSpace> {
    mmio: M,
    base: u64,
    clk_hz: u64,
}

impl<M: MmioSpace> Pwm<M> {
    pub fn new(mmio: M, base: u64, clk_hz: u64) -> Self {
        Self { mmio, base, clk_hz }
    }

    /// Continuous output on `ch`: `period_ns` with `duty_ns` active. Returns the
    /// (period, duty) in input-clock cycles. A duty longer than the period is refused.
    pub fn configure(&self, ch: u8, period_ns: u64, duty_ns: u64, inverted: bool) -> SocResult<(u32, u32)> {
        if ch > 3 || duty_ns > period_ns || period_ns == 0 {
            return Err(SocError::InvalidArg);
        }
        let period = (u128::from(self.clk_hz) * u128::from(period_ns) / 1_000_000_000) as u64;
        let duty = (u128::from(self.clk_hz) * u128::from(duty_ns) / 1_000_000_000) as u64;
        let period = u32::try_from(period).ok().filter(|&p| p >= 2).ok_or(SocError::InvalidArg)?;
        let duty = duty as u32;
        let b = self.base + u64::from(ch) * PWM_CHANNEL_STRIDE;
        let pol = if inverted { PWM_INACTIVE_POSITIVE } else { PWM_DUTY_POSITIVE };
        // Disabled while the period and duty change, so no partial cycle reaches the pin.
        self.mmio.write32(b + PWM_CTRL, PWM_CONTINUOUS | pol);
        self.mmio.write32(b + PWM_PERIOD, period);
        self.mmio.write32(b + PWM_DUTY, duty);
        self.mmio.write32(b + PWM_CTRL, PWM_CONTINUOUS | pol | PWM_ENABLE);
        Ok((period, duty))
    }

    pub fn disable(&self, ch: u8) {
        let b = self.base + u64::from(ch & 3) * PWM_CHANNEL_STRIDE;
        self.mmio.modify32(b + PWM_CTRL, PWM_ENABLE, 0);
    }

    /// Backlight brightness 0..=255 on PWM0 channel 0.
    pub fn set_backlight(&self, level: u8) -> SocResult<(u32, u32)> {
        self.configure(0, BACKLIGHT_PERIOD_NS, BACKLIGHT_PERIOD_NS * u64::from(level) / 255, false)
    }
}

/// Sounds the beeper (GPIO4_A3, no PWM block behind it) at `hz` for `ms`, toggling it in
/// software, and leaves it low. Busy-waits: for short UI clicks and alarms.
pub fn beep<M: MmioSpace, T: MmioSpace + ?Sized>(gpio: &Gpio<M>, clock: &T, hz: u32, ms: u32) -> SocResult<u32> {
    if hz == 0 || hz > 20_000 {
        return Err(SocError::InvalidArg);
    }
    let half_us = 500_000 / u64::from(hz);
    let toggles = u64::from(ms) * 1000 / half_us;
    gpio.set_output(dho900::BEEPER, false);
    let mut level = false;
    for _ in 0..toggles {
        level = !level;
        gpio.write(dho900::BEEPER, level);
        clock.delay_us(half_us);
    }
    gpio.write(dho900::BEEPER, false);
    Ok((toggles / 2) as u32)
}

// --- Watchdog -----------------------------------------------------------------------------------

pub const WDT_BASE: u64 = 0xFF84_8000;
pub const WDT_CR: u64 = 0x00;
pub const WDT_TORR: u64 = 0x04;
pub const WDT_CCVR: u64 = 0x08;
pub const WDT_CRR: u64 = 0x0C;
pub const WDT_STAT: u64 = 0x10;
pub const WDT_EOI: u64 = 0x14;
pub const WDT_EN: u32 = 1 << 0;
/// Restart key for `CRR`.
pub const WDT_KICK: u32 = 0x76;

/// The smallest `TOP` whose period (`2^(16 + TOP)` cycles) lasts at least `timeout_ms`; the
/// longest one when none does. Returns (top, the period in ms).
pub fn wdt_top(clk_hz: u64, timeout_ms: u64) -> SocResult<(u32, u64)> {
    if clk_hz == 0 {
        return Err(SocError::InvalidArg);
    }
    let period_ms = |top: u32| (1u64 << (16 + top)) * 1000 / clk_hz;
    let top = (0..=15).find(|&t| period_ms(t) >= timeout_ms).unwrap_or(15);
    Ok((top, period_ms(top)))
}

/// DesignWare watchdog: resets the SoC when not kicked in time. Once started it cannot be
/// stopped, only kicked.
pub struct Watchdog<M: MmioSpace> {
    mmio: M,
    base: u64,
}

impl<M: MmioSpace> Watchdog<M> {
    pub fn new(mmio: M) -> Self {
        Self { mmio, base: WDT_BASE }
    }

    /// Starts it with at least `timeout_ms` (the longest period when the asked one is longer);
    /// returns the period set.
    pub fn start(&self, clk_hz: u64, timeout_ms: u64) -> SocResult<u64> {
        let (top, ms) = wdt_top(clk_hz, timeout_ms)?;
        self.mmio.write32(self.base + WDT_TORR, top | (top << 4));
        self.kick();
        self.mmio.write32(self.base + WDT_CR, WDT_EN); // system reset on expiry
        Ok(ms)
    }

    pub fn kick(&self) {
        self.mmio.write32(self.base + WDT_CRR, WDT_KICK);
    }

    pub fn is_running(&self) -> bool {
        self.mmio.read32(self.base + WDT_CR) & WDT_EN != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpio::SWPORTA_DR;
    use crate::mmio::MockMmio;

    #[test]
    fn tsadc_table_conversions_and_shutdown_arming() {
        assert!(CODE_TABLE.windows(2).all(|w| w[0].0 < w[1].0 && w[1].1 - w[0].1 == 5_000), "codes rise, 5 degree steps");
        assert_eq!(code_to_mc(470), Some(0));
        assert_eq!(code_to_mc(677), Some(120_000));
        assert_eq!(code_to_mc(681), Some(122_500), "interpolated");
        assert_eq!(code_to_mc(300), None, "below the table");
        assert_eq!(code_to_mc(900), None, "above the table");
        assert_eq!(mc_to_code(120_000), Some(677), "the DHO900 shutdown code");
        assert_eq!(mc_to_code(118_000), Some(673), "rounded down: trips at or below the temperature");
        assert!(code_to_mc(mc_to_code(118_000).unwrap()).unwrap() <= 118_000);
        assert_eq!(mc_to_code(130_000), None);
        for t in (-40_000..=125_000).step_by(1_000) {
            let c = mc_to_code(t).unwrap();
            assert!(code_to_mc(c).unwrap() <= t, "round trip never above at {t}");
        }

        let m = MockMmio::new();
        let ts = Tsadc::new(&m);
        assert_eq!(ts.arm_shutdown(&[CHAN_CPU, CHAN_GPU], SHUTDOWN_MC, ShutdownMode::Cru), Ok(677));
        assert_eq!(m.get(TSADC_BASE + TSADC_COMP0_SHUT), 677, "CPU comparator");
        assert_eq!(m.get(TSADC_BASE + TSADC_COMP0_SHUT + 4), 677, "GPU comparator");
        assert_eq!(m.get(TSADC_BASE + TSADC_INT_EN), (1 << 8) | (1 << 9), "both channels reset through the CRU");
        let auto = m.get(TSADC_BASE + TSADC_AUTO_CON);
        assert_eq!(auto, AUTO_EN | AUTO_Q_SEL | AUTO_TSHUT_POLARITY_HIGH | (1 << 4) | (1 << 5), "auto mode on both sources");
        let writes = m.writes_to(TSADC_BASE + TSADC_AUTO_CON);
        assert_eq!((writes[0], writes.last().unwrap() & AUTO_EN), (0, AUTO_EN), "disabled while programmed, enabled last");
        assert_eq!(m.get(TSADC_BASE + TSADC_AUTO_PERIOD), 187_500, "250 ms at 750 kHz");
        assert_eq!(ts.arm_shutdown(&[2], SHUTDOWN_MC, ShutdownMode::Gpio), Err(SocError::InvalidArg), "two channels only");
        assert_eq!(ts.arm_shutdown(&[0], 200_000, ShutdownMode::Gpio), Err(SocError::InvalidArg), "outside the table");
        m.set(TSADC_BASE + TSADC_DATA0, 555);
        assert_eq!(ts.read_mc(CHAN_CPU), Ok(50_000));
        m.set(TSADC_BASE + TSADC_DATA0 + 4, 5);
        assert_eq!(ts.read_mc(CHAN_GPU), Err(SocError::Io), "a code off the table is a fault");
    }

    #[test]
    fn pwm_backlight_beeper_and_watchdog() {
        let m = MockMmio::new();
        let pwm = Pwm::new(&m, PWM_BASE, 100_000_000);
        assert_eq!(pwm.set_backlight(255), Ok((2_500, 2_500)), "full: 25 us at 100 MHz");
        assert_eq!(pwm.set_backlight(51), Ok((2_500, 500)), "20 %");
        assert_eq!(m.get(PWM_BASE + PWM_CTRL), PWM_CONTINUOUS | PWM_DUTY_POSITIVE | PWM_ENABLE);
        let ctrl_writes = m.writes_to(PWM_BASE + PWM_CTRL);
        assert_eq!(ctrl_writes[ctrl_writes.len() - 2] & PWM_ENABLE, 0, "disabled while reprogrammed");
        assert_eq!(pwm.configure(1, 1_000, 2_000, false), Err(SocError::InvalidArg), "duty over period");
        pwm.configure(2, 1_000_000, 250_000, true).unwrap();
        assert_eq!(m.get(PWM_BASE + 0x20 + PWM_PERIOD), 100_000, "channel 2 period");
        assert_eq!(m.get(PWM_BASE + 0x20 + PWM_CTRL) & PWM_INACTIVE_POSITIVE, PWM_INACTIVE_POSITIVE, "inverted");
        pwm.disable(0);
        assert_eq!(m.get(PWM_BASE + PWM_CTRL) & PWM_ENABLE, 0);

        let gm = MockMmio::new();
        let gpio = Gpio::new(&gm);
        assert_eq!(beep(&gpio, &gm, 2_000, 10), Ok(20), "2 kHz for 10 ms is 20 cycles");
        let bit = dho900::BEEPER.mask();
        let toggles = gm.writes_to(0xFF79_0000 + SWPORTA_DR).iter().filter(|v| *v & bit != 0).count();
        assert_eq!(toggles, 20, "20 high phases");
        assert_eq!(gm.get(0xFF79_0000 + SWPORTA_DR) & bit, 0, "left low");
        assert!(gm.now_us() >= 10_000, "it took the 10 ms");
        assert_eq!(beep(&gpio, &gm, 0, 10), Err(SocError::InvalidArg));

        assert_eq!(wdt_top(24_000_000, 1_000), Ok((9, 1_398)), "2^25 cycles at 24 MHz: 1.4 s");
        assert_eq!(wdt_top(24_000_000, 1), Ok((0, 2)));
        assert_eq!(wdt_top(24_000_000, 10_000_000), Ok((15, 89_478)), "the longest period when asked for more");
        let wm = MockMmio::new();
        let wdt = Watchdog::new(&wm);
        assert_eq!(wdt.start(24_000_000, 5_000), Ok(5_592));
        assert_eq!(wm.get(WDT_BASE + WDT_TORR), 11 | (11 << 4));
        assert_eq!(wm.writes_to(WDT_BASE + WDT_CRR), [WDT_KICK], "kicked before enabling");
        assert!(wdt.is_running());
        assert_eq!(wm.writes().last(), Some(&(WDT_BASE + WDT_CR, WDT_EN)), "enabled last");
    }
}
