//! Clocks and resets of the two audio blocks. Both derive from the GPLL, whose rate the caller reads
//! from the clock controller.

use crate::regs::*;
use crate::{AudioError, MmioSpace};

/// 256 times the 48 kHz sample rate, on the MCLK pad and in the controller.
pub const I2S_MCLK_HZ: u32 = 12_288_000;

const RESET_US: u64 = 10;

/// The smallest numerator and denominator with `target_hz = source_hz * numerator / denominator`.
/// Refuses a rate that 16-bit fields cannot give exactly: an approximate sample clock drifts.
pub fn exact_fraction(source_hz: u32, target_hz: u32) -> Result<(u16, u16), AudioError> {
    let (mut divisor, mut rest) = (source_hz, target_hz);
    while rest != 0 {
        (divisor, rest) = (rest, divisor % rest);
    }
    let error = AudioError::ClockRatio { source_hz, target_hz };
    if target_hz == 0 || target_hz >= source_hz {
        return Err(error);
    }
    match (u16::try_from(target_hz / divisor), u16::try_from(source_hz / divisor)) {
        (Ok(numerator), Ok(denominator)) => Ok((numerator, denominator)),
        _ => Err(error),
    }
}

/// Gives I2S1 its 12.288 MHz master clock, resets it and connects its pads. The controller must be
/// stopped: this interrupts its clock.
pub fn enable_i2s1(io: &impl MmioSpace, gpll_hz: u32) -> Result<(), AudioError> {
    // The divider halves the GPLL ahead of the fraction.
    let (numerator, denominator) = exact_fraction(gpll_hz / 2, I2S_MCLK_HZ)?;
    if gpll_hz % 2 != 0 {
        return Err(AudioError::ClockRatio { source_hz: gpll_hz, target_hz: I2S_MCLK_HZ });
    }
    io.write32(CRU_GATE_I2S1, hiword(GATE_I2S1_TX, GATE_I2S1_TX));
    io.write32(CRU_CLKSEL_I2S1_TX, hiword(CLKSEL_I2S1_TX_MASK, CLKSEL_I2S1_TX_GPLL_FRAC | 1));
    io.write32(CRU_CLKSEL_I2S1_TX_FRAC, u32::from(numerator) << 16 | u32::from(denominator));
    io.write32(CRU_GATE_AUDIO, hiword(GATE_AUDIO_BUS | GATE_I2S1_BUS, 0));
    io.write32(CRU_GATE_I2S1, hiword(GATE_I2S1_TX, 0));
    io.write32(CRU_RESET_AUDIO_BUS, hiword(RESET_I2S1_BUS, RESET_I2S1_BUS));
    io.write32(CRU_RESET_AUDIO, hiword(RESET_I2S1_TX_RX, RESET_I2S1_TX_RX));
    io.delay_us(RESET_US);
    io.write32(CRU_RESET_AUDIO_BUS, hiword(RESET_I2S1_BUS, 0));
    io.write32(CRU_RESET_AUDIO, hiword(RESET_I2S1_TX_RX, 0));
    io.delay_us(RESET_US);

    io.write32(GRF_GROUP_I2S, hiword(0x0c00, 0));
    io.write32(GRF_SOC_CON1, hiword(bit(5), bit(5)));
    io.write32(GRF_SOC_CON2, hiword(bit(1), bit(1)));
    // MCLK and SCLK, LRCK and SDO0, SDI0: function 1.
    io.write32(GRF_MUX_GPIO1_A0_A3, hiword(0x7700, 0x1100));
    io.write32(GRF_MUX_GPIO1_A4_A7, hiword(0x7070, 0x1010));
    io.write32(GRF_MUX_GPIO1_B0_B3, hiword(0x7000, 0x1000));
    Ok(())
}

/// Clocks and resets the PDM block and connects its pads. Returns its master clock rate, for
/// [`crate::PdmConfig::mclk_hz`]. The controller must be stopped.
pub fn enable_pdm(io: &impl MmioSpace, gpll_hz: u32) -> u32 {
    let divider = (io.read32(CRU_CLKSEL_GPLL_DIV) >> 8 & 0x1f) + 1;
    io.write32(CRU_GATE_AUDIO, hiword(GATE_PDM, GATE_PDM));
    io.write32(CRU_CLKSEL_PDM, hiword(CLKSEL_PDM_MASK, 0));
    io.write32(CRU_GATE_GPLL_TAPS, hiword(bit(1), 0));
    io.write32(CRU_GATE_AUDIO, hiword(GATE_AUDIO_BUS | GATE_PDM, 0));
    io.write32(CRU_RESET_AUDIO, hiword(RESET_PDM, RESET_PDM));
    io.delay_us(RESET_US);
    io.write32(CRU_RESET_AUDIO, hiword(RESET_PDM, 0));
    io.delay_us(RESET_US);

    io.write32(GRF_GROUP_PDM, hiword(0x3, 0));
    // CLK1 and SDI1: function 3.
    io.write32(GRF_MUX_GPIO1_A4_A7, hiword(0x0007, 0x0003));
    io.write32(GRF_MUX_GPIO1_B0_B3, hiword(0x0700, 0x0300));
    gpll_hz / divider
}
