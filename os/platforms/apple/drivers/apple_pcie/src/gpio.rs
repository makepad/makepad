//! GPIO pins used for PCIe reset on Apple's `gpio,t8101` controller.
#![forbid(unsafe_code)]

use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_core::hal::HalError;

pub const PIN_DATA: u32 = 1 << 0;
pub const PIN_CFG_MASK: u32 = 0x7 << 1;
pub const PIN_CFG_IN: u32 = 0 << 1;
pub const PIN_CFG_OUT: u32 = 1 << 1;
const PIN_ALT_INPUT: u32 = 1 << 4;
pub const PIN_FUNC_MASK: u32 = 0x3 << 5;
pub const PIN_CFG_DONE: u32 = 1 << 9;
pub const PIN_LOCK: u32 = 1 << 21;
pub const PIN_PERIPH_MASK: u32 = 0x7e;

/// Minimum time from power valid to PERST# release.
pub const T_PVPERL_NS: u64 = 100_000_000;
/// Minimum time from reference clock stable to PERST# release.
pub const T_PERST_CLK_NS: u64 = 100_000;

/// Byte offset of a pin's 32-bit register within the bank.
pub fn pin_reg(pin: u32) -> Option<u32> {
    pin.checked_mul(4)
}

pub struct T8101Gpio<M: Mmio> {
    mmio: M,
    pin_count: u32,
}

impl<M: Mmio> T8101Gpio<M> {
    pub fn new(mmio: M, pin_count: u32) -> Self {
        Self { mmio, pin_count }
    }

    fn offset(&self, pin: u32) -> Result<u32, HalError> {
        if pin >= self.pin_count {
            return Err(HalError::InvalidArg);
        }
        pin_reg(pin).ok_or(HalError::InvalidArg)
    }

    pub fn read_raw(&self, pin: u32) -> Result<u32, HalError> {
        Ok(self.mmio.r32(self.offset(pin)?))
    }

    pub fn read_level(&self, pin: u32) -> Result<bool, HalError> {
        Ok(self.read_raw(pin)? & PIN_DATA != 0)
    }

    /// Select GPIO output (clearing peripheral mux bits) and its level in one write, preserving electrical settings.
    pub fn set_output(&self, pin: u32, high: bool) -> Result<(), HalError> {
        let offset = self.offset(pin)?;
        let raw = self.mmio.r32(offset);
        if raw & PIN_LOCK != 0 {
            return Err(HalError::Unsupported);
        }
        let preserved = raw & !(PIN_DATA | PIN_CFG_MASK | PIN_ALT_INPUT | PIN_FUNC_MASK);
        self.mmio.w32(offset, preserved | PIN_CFG_OUT | PIN_CFG_DONE | u32::from(high));
        Ok(())
    }

    /// Selects a peripheral pin-mux function (e.g. `func = 2` for `CLKREQ#`), preserving electrical
    /// settings and silently succeeding if iBoot locked the pin.
    pub fn set_peripheral_func(&self, pin: u32, func: u32) -> Result<(), HalError> {
        let offset = self.offset(pin)?;
        let raw = self.mmio.r32(offset);
        if raw & PIN_LOCK != 0 {
            return Ok(());
        }
        let preserved = raw & !(PIN_CFG_MASK | PIN_FUNC_MASK);
        self.mmio.w32(offset, preserved | PIN_CFG_IN | ((func & 0x3) << 5) | PIN_CFG_DONE);
        Ok(())
    }

    pub fn assert_perst(&self, pin: u32) -> Result<(), HalError> {
        self.set_output(pin, false)
    }

    pub fn deassert_perst(&self, pin: u32) -> Result<(), HalError> {
        self.set_output(pin, true)
    }

    /// Drive active-low PERST# through the power and reference-clock settling intervals.
    pub fn release_perst_with_delays(&self, pin: u32, clock: &impl Clock) -> Result<(), HalError> {
        self.assert_perst(pin)?;
        for delay in [T_PVPERL_NS, T_PERST_CLK_NS] {
            let start = clock.now_ns();
            loop {
                let elapsed = clock.now_ns().wrapping_sub(start);
                if elapsed >= delay {
                    break;
                }
                clock.wait(delay - elapsed);
            }
        }
        self.deassert_perst(pin)
    }
}
