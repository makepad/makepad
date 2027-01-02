//! Register addresses and fields, from `rk3566.rk3566-audio` and `rk3566.rk3566-soc-io-map`.

pub const fn bit(n: u32) -> u32 {
    1 << n
}

/// The write that sets the `mask` bits of a write-masked register to `value` and no others.
pub const fn hiword(mask: u32, value: u32) -> u32 {
    assert!(mask <= 0xffff && value & !mask == 0);
    mask << 16 | value
}

// Clocks and resets, write-masked except the fraction. A gate bit of 1 stops a clock, a reset bit of
// 1 holds a block.
pub const CRU_CLKSEL_I2S1_TX: u64 = 0xfdd2_013c;
/// Numerator [31:16], denominator [15:0]. No write mask.
pub const CRU_CLKSEL_I2S1_TX_FRAC: u64 = 0xfdd2_0140;
pub const CRU_CLKSEL_PDM: u64 = 0xfdd2_015c;
pub const CRU_CLKSEL_GPLL_DIV: u64 = 0xfdd2_022c;
pub const CRU_GATE_AUDIO: u64 = 0xfdd2_0314;
pub const CRU_GATE_I2S1: u64 = 0xfdd2_0318;
/// Gates of the GPLL's fixed taps. Bit 1: the one that feeds the PDM.
pub const CRU_GATE_GPLL_TAPS: u64 = 0xfdd2_038c;
pub const CRU_RESET_AUDIO_BUS: u64 = 0xfdd2_0410;
pub const CRU_RESET_AUDIO: u64 = 0xfdd2_0414;

/// Output clock [15], fraction or divider [11:10], source [9:8], divider [6:0].
pub const CLKSEL_I2S1_TX_MASK: u32 = 0x8f7f;
/// The output pad carries the controller's own clock, which the fraction makes from the GPLL.
pub const CLKSEL_I2S1_TX_GPLL_FRAC: u32 = 1 << 10;
/// [9:8] = 0: the GPLL's nominal 300 MHz tap.
pub const CLKSEL_PDM_MASK: u32 = 0x0300;
/// The bus clocks that audio shares with the interrupt controller: opened, never closed here.
pub const GATE_AUDIO_BUS: u32 = bit(1) | bit(3);
pub const GATE_I2S1_BUS: u32 = bit(11);
pub const GATE_PDM: u32 = bit(14) | bit(15);
pub const GATE_I2S1_TX: u32 = bit(8) | bit(9) | bit(10) | bit(11);
pub const RESET_I2S1_BUS: u32 = bit(12);
pub const RESET_I2S1_TX_RX: u32 = bit(2) | bit(3);
pub const RESET_PDM: u32 = bit(7) | bit(8);

// Pin functions and routing in SYS_GRF, write-masked.
pub const GRF_MUX_GPIO1_A0_A3: u64 = 0xfdc6_0000;
pub const GRF_MUX_GPIO1_A4_A7: u64 = 0xfdc6_0004;
pub const GRF_MUX_GPIO1_B0_B3: u64 = 0xfdc6_0008;
/// I2S1 group in [11:10].
pub const GRF_GROUP_I2S: u64 = 0xfdc6_0310;
/// PDM group in [1:0].
pub const GRF_GROUP_PDM: u64 = 0xfdc6_0314;
/// Bit 5: the MCLK pad carries the transmitter's clock.
pub const GRF_SOC_CON1: u64 = 0xfdc6_0504;
/// Bit 1: the transmitter's master clock comes from the CRU and leaves through the pad.
pub const GRF_SOC_CON2: u64 = 0xfdc6_0508;

// GPIO1_B0, in the low half of its bank.
pub const GPIO1_DATA_L: u64 = 0xfe74_0000;
pub const GPIO1_DIR_L: u64 = 0xfe74_0008;
pub const PIN_AMP: u32 = bit(8);

// I2S1.
pub const I2S1: u64 = 0xfe41_0000;
pub const I2S_TXCR: u64 = I2S1;
pub const I2S_CKR: u64 = I2S1 + 0x08;
pub const I2S_TXFIFOLR: u64 = I2S1 + 0x0c;
pub const I2S_DMACR: u64 = I2S1 + 0x10;
pub const I2S_INTCR: u64 = I2S1 + 0x14;
pub const I2S_INTSR: u64 = I2S1 + 0x18;
pub const I2S_XFER: u64 = I2S1 + 0x1c;
pub const I2S_CLR: u64 = I2S1 + 0x20;
pub const I2S_TXDR: u64 = I2S1 + 0x24;
pub const I2S_CLKDIV: u64 = I2S1 + 0x38;
pub const I2S_VERSION: u64 = I2S1 + 0x3c;
pub const I2S_VERSION_VALUE: u32 = 0x2015_0001;
/// Data outputs 0 to 3 from paths 0 to 3, two channels, I2S format, 16 bits, both in one word.
pub const TXCR_STEREO_16: u32 = 3 << 29 | 2 << 27 | 1 << 25 | 15;
/// Both directions use the transmitter's LRCK.
pub const CKR_COMMON_TX: u32 = 1 << 28;
pub const TXFIFO_LEVEL_MASK: u32 = 0x3f;
pub const INTCR_RX_THRESHOLD_RESET: u32 = 0x1f << 20;
pub const INTCR_TX_THRESHOLD_SHIFT: u32 = 4;
pub const INTCR_TX_UNDERRUN_CLEAR: u32 = bit(2);
pub const INTCR_TX_UNDERRUN_ENABLE: u32 = bit(1);
pub const INTCR_TX_EMPTY_ENABLE: u32 = bit(0);
pub const INTSR_TX_UNDERRUN: u32 = bit(1);
pub const XFER_TX: u32 = bit(0);
pub const CLR_TX_RX: u32 = 0x3;

// PDM.
pub const PDM: u64 = 0xfe44_0000;
pub const PDM_SYSCONFIG: u64 = PDM;
pub const PDM_CTRL0: u64 = PDM + 0x04;
pub const PDM_CTRL1: u64 = PDM + 0x08;
pub const PDM_CLK_CTRL: u64 = PDM + 0x0c;
pub const PDM_HPF_CTRL: u64 = PDM + 0x10;
pub const PDM_FIFO_CTRL: u64 = PDM + 0x14;
pub const PDM_DMA_CTRL: u64 = PDM + 0x18;
pub const PDM_INT_EN: u64 = PDM + 0x1c;
pub const PDM_INT_CLR: u64 = PDM + 0x20;
pub const PDM_INT_ST: u64 = PDM + 0x24;
pub const PDM_RXFIFO: u64 = PDM + 0x30;
pub const PDM_VERSION: u64 = PDM + 0x58;
pub const PDM_VERSION_VALUE: u32 = 0x5931_3031;
pub const SYSCONFIG_START: u32 = bit(2);
pub const SYSCONFIG_CLEAR: u32 = bit(0);
/// Path 0 alone, unused filters gated, the reset value of the integer divider, 16 bits. Both
/// channels share a word, left in the low half.
pub const CTRL0_PATH0_16: u32 = bit(27) | bit(25) | 3 << 8 | 15;
pub const CTRL0_RATE_SHIFT: u32 = 5;
/// Paths 0 to 3 take data lines 1, 0, 2 and 3.
pub const CLK_CTRL_INPUT_MAP: u32 = 3 << 14 | 2 << 12 | 0 << 10 | 1 << 8;
/// With the fractional divider, which is 0. The CIC filter's ratio is in [1:0].
pub const CLK_CTRL_CLOCK_ON: u32 = bit(5);
/// Both channels at 60 Hz: microphones have an offset.
pub const HPF_60HZ: u32 = bit(3) | bit(2) | 1;
pub const FIFO_LEVEL_MASK: u32 = 0xff;
pub const FIFO_THRESHOLD_SHIFT: u32 = 8;
/// DMA off, its watermark at the reset value.
pub const DMA_OFF: u32 = 0x1f;
pub const INT_THRESHOLD: u32 = bit(0);
pub const INT_OVERFLOW: u32 = bit(1);
