//! What the loader left of the MicroDuck's temperature converter, face button and fan, by reads alone:
//! rk3566.microduck-face-board-v1 "Button, fan and temperature". A block without its clock or in reset
//! is not read, since the access could hang the bus, and neither is changed for it.
#![forbid(unsafe_code)]

use super::{cru::{Block, Cru}, face_button, gpio::{Bank, Pin}, thermal_fan::{self, ANALOGUE, AUTO_CON, DATA0, DATA1, PWM2}};
use core::fmt;
use makepad_os_rk3399_soc::mmio::MmioSpace;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tsadc {
    pub auto_con: u32,
    /// The SoC's sensor, then the GPU's.
    pub data: [u32; 2],
}

/// PWM8's own registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pwm8 {
    pub count: u32,
    pub period: u32,
    pub duty: u32,
    pub control: u32,
}

/// Each `None` was not read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThermalIo {
    pub tsadc_clocked: bool,
    /// The switches of its analogue part, which are in a block that always runs.
    pub tsadc_analogue: u32,
    /// Also `None` while the block is held in reset.
    pub tsadc: Option<Tsadc>,
    pub button_down: Option<bool>,
    pub tach_high: Option<bool>,
    pub pwm8_clocked: bool,
    /// Also `None` while the block is held in reset.
    pub pwm8: Option<Pwm8>,
}

pub fn survey(io: &impl MmioSpace) -> ThermalIo {
    let cru = Cru::new(io);
    let runs = |block| cru.is_enabled(block) == Ok(true);
    let level = |pin: Pin| Bank::open(io, runs(Block::Gpio(pin.bank())).then_some(pin.bank())?).ok()?.read(pin).ok();
    ThermalIo {
        tsadc_clocked: runs(Block::Tsadc),
        tsadc_analogue: io.read32(ANALOGUE),
        tsadc: cru.is_running(Block::Tsadc).then(|| Tsadc { auto_con: io.read32(AUTO_CON), data: [DATA0, DATA1].map(|reg| io.read32(reg)) }),
        button_down: level(face_button::PIN).map(|high| !high),
        tach_high: level(thermal_fan::TACH),
        pwm8_clocked: runs(Block::Pwm2),
        pwm8: cru.is_running(Block::Pwm2).then(|| {
            let [count, period, duty, control] = [0x0, 0x4, 0x8, 0xc].map(|off| io.read32(PWM2 + off));
            Pwm8 { count, period, duty, control }
        }),
    }
}

/// A value, or that there is none.
struct Known<T>(Option<T>);
impl<T: fmt::Display> fmt::Display for Known<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(value) => value.fmt(f),
            None => f.write_str("unknown"),
        }
    }
}

impl fmt::Display for ThermalIo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "tsadc(gate={} grf_con={:08x}", self.tsadc_clocked, self.tsadc_analogue)?;
        match self.tsadc {
            Some(Tsadc { auto_con, data: [soc, gpu] }) => write!(f, " auto_con={auto_con:08x} data0={soc:08x} data1={gpu:08x} soc_temp_mc={} gpu_temp_mc={}",
                Known(thermal_fan::decode_mc(auto_con, 0, soc)), Known(thermal_fan::decode_mc(auto_con, 1, gpu)))?,
            None if self.tsadc_clocked => f.write_str(" held in reset")?,
            None => {}
        }
        write!(f, ") button_down={} tach_high={} pwm8(gate={}", Known(self.button_down), Known(self.tach_high), self.pwm8_clocked)?;
        match self.pwm8 {
            Some(Pwm8 { count, period, duty, control }) => write!(f, " count={count} period={period} duty={duty} control={control:08x})"),
            None if self.pwm8_clocked => f.write_str(" held in reset)"),
            None => f.write_str(")"),
        }
    }
}
