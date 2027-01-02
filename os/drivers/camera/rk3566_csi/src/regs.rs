//! Register addresses and fields, from `rk3566.rk3566-csi-gc2093` and `rk3566.rk3566-soc-io-map`.

pub const fn bit(n: u32) -> u32 {
    1 << n
}

// Power management unit: PD_VI is bit 6 of the power state and gate, bit 3 of the bus idle request,
// acknowledge and state.
pub const PMU_BUS_IDLE_REQUEST: u32 = 0xfdd9_0050;
pub const PMU_BUS_IDLE_ACK: u32 = 0xfdd9_0060;
pub const PMU_BUS_IDLE_STATE: u32 = 0xfdd9_0068;
pub const PMU_PWR_DOMAIN_STATUS: u32 = 0xfdd9_0098;
pub const PMU_PWR_GATE: u32 = 0xfdd9_00a0;
pub const PD_VI_OFF: u32 = bit(6);
pub const PD_VI_BUS_IDLE: u32 = bit(3);

// Pad voltage of VCCIO6, the I/O domain of every camera pin.
pub const PMU_GRF_VSEL_LOW: u32 = 0xfdc2_0140;
pub const PMU_GRF_VSEL_3V3: u32 = 0xfdc2_0144;
pub const VCCIO6_1V8: u32 = bit(6);
pub const VCCIO6_2V5: u32 = bit(13);
pub const VCCIO6_3V3: u32 = bit(6);
/// The pads' IDDQ test mode, in the 3.3 V register.
pub const VCCIO6_IDDQ: u32 = bit(13);

// Clocks and resets, write-masked. A gate bit of 1 stops a clock, a reset bit of 1 holds a block.
pub const CRU_CLKSEL_VI: u32 = 0xfdd2_0188;
pub const CRU_CLKSEL_CIF_OUT: u32 = 0xfdd2_018c;
pub const CRU_GATE_VI: u32 = 0xfdd2_0348;
pub const CRU_GATE_CSI: u32 = 0xfdd2_034c;
pub const CRU_GATE_GPIO: u32 = 0xfdd2_037c;
pub const CRU_GATE_PHY: u32 = 0xfdd2_0384;
pub const CRU_RESET_VI: u32 = 0xfdd2_043c;
pub const CRU_RESET_PHY: u32 = 0xfdd2_046c;

/// aclk_vi [1:0] and dclk_vicap [15:14].
pub const CLKSEL_VI_MASK: u32 = 0xc003;
/// aclk_vi 400 MHz nominal, dclk_vicap 300 MHz nominal.
pub const CLKSEL_VI_VALUE: u32 = 1 << 14;
/// Source [15:14] and divider [13:8] of clk_cif_out.
pub const CLKSEL_CIF_OUT_MASK: u32 = 0xff00;
/// GPLL 1188 MHz / 44 = 27 MHz.
pub const CLKSEL_CIF_OUT_27M: u32 = 43 << 8;
/// The 24 MHz crystal / 1.
pub const CLKSEL_CIF_OUT_24M: u32 = 2 << 14;
/// The bus clocks that the ISP shares: opened when needed, never closed here.
pub const GATE_VI_BUS: u32 = 0x3f;
pub const GATE_VICAP: u32 = bit(9) | bit(10) | bit(11);
pub const GATE_CSI_HOST: u32 = bit(4);
pub const GATE_CIF_OUT: u32 = bit(8);
pub const GATE_GPIO3_GPIO4: u32 = bit(6) | bit(8);
pub const GATE_PHY: u32 = bit(13);
pub const RESET_VICAP: u32 = bit(7) | bit(8) | bit(9) | bit(10) | bit(11);
pub const RESET_CSI_HOST: u32 = bit(15);
pub const RESET_RECEIVER: u32 = RESET_VICAP | RESET_CSI_HOST;
pub const RESET_PHY: u32 = bit(10);
/// The receiver's gate registers, each with the gates to open and those to close again.
pub const RECEIVER_GATES: [(u32, u32, u32); 3] = [
    (CRU_GATE_VI, GATE_VI_BUS | GATE_VICAP, GATE_VICAP),
    (CRU_GATE_CSI, GATE_CSI_HOST, GATE_CSI_HOST),
    (CRU_GATE_PHY, GATE_PHY, GATE_PHY),
];

// Pin functions and PHY routing in SYS_GRF, write-masked.
pub const GRF_MUX_GPIO3_C4_C7: u32 = 0xfdc6_0054;
pub const GRF_MUX_GPIO4_B4_B7: u32 = 0xfdc6_006c;
pub const GRF_MUX_GPIO4_C0_C3: u32 = 0xfdc6_0070;
pub const GRF_I2C_GROUP: u32 = 0xfdc6_0300;
pub const GRF_VI_CON0: u32 = 0xfdc6_0340;
pub const GRF_VI_CON1: u32 = 0xfdc6_0344;
/// Clock lane 0 and data lanes 0 and 1 on, data lanes 2 and 3 off.
pub const VI_CON0_MASK: u32 = 0x01f0;
pub const VI_CON0_TWO_LANES: u32 = 0x0130;
/// Split mode and both lane selects, all 0: one unsplit PHY.
pub const VI_CON1_MASK: u32 = 0x1880;

// GPIO3_C6 (PWDN) and GPIO4_C1 (reset) are in the high half of their banks. High operates the sensor.
pub const GPIO3_DATA_H: u32 = 0xfe76_0004;
pub const GPIO3_DIR_H: u32 = 0xfe76_000c;
/// The level at each pad of the whole bank, which only reads.
pub const GPIO3_LEVEL: u32 = 0xfe76_0070;
pub const GPIO4_DATA_H: u32 = 0xfe77_0004;
pub const GPIO4_DIR_H: u32 = 0xfe77_000c;
pub const GPIO4_LEVEL: u32 = 0xfe77_0070;
pub const PIN_PWDN: u32 = bit(6);
pub const PIN_RESET: u32 = bit(1);

// CSI D-PHY.
pub const PHY_LANE_ENABLE: u32 = 0xfe87_0000;
pub const PHY_CLOCK_MODE: u32 = 0xfe87_0080;
pub const PHY_CLOCK_LANE_MODE: u32 = 0xfe87_0128;
pub const PHY_SETTLE_CLOCK: u32 = 0xfe87_0160;
pub const PHY_SETTLE_DATA0: u32 = 0xfe87_01e0;
pub const PHY_SETTLE_DATA1: u32 = 0xfe87_0260;
/// Clock lane 6, data lanes 0 and 1 at 2 and 3, and bit 0 as in the manual's recipe.
pub const PHY_TWO_LANES: u32 = 0x4d;
/// The enable bits of the clock lane and all four data lanes.
pub const PHY_LANES_MASK: u32 = 0x7c;
pub const PHY_NOT_DIGITAL_RESET: u32 = bit(0);
pub const PHY_DUAL_CLOCK_LANES: u32 = bit(6);
pub const PHY_CLOCK_LANE_MODE_MASK: u32 = 0x30;
pub const PHY_SETTLE_MASK: u32 = 0x3f;

// CSI host.
pub const HOST_VERSION: u32 = 0xfdfb_0000;
pub const HOST_LANES: u32 = 0xfdfb_0004;
pub const HOST_RUN: u32 = 0xfdfb_0010;
pub const HOST_PHY_STATE: u32 = 0xfdfb_0014;
/// The data types whose lines the host may check for errors. Reception does not need them.
pub const HOST_DATA_IDS1: u32 = 0xfdfb_0018;
pub const HOST_ERRORS1: u32 = 0xfdfb_0020;
pub const HOST_ERRORS2: u32 = 0xfdfb_0024;
pub const HOST_CONTROL: u32 = 0xfdfb_0040;
/// Data lanes 0 and 1 and the clock lane in stop state.
pub const PHY_STATE_STOPPED: u32 = bit(4) | bit(5) | bit(10);
/// CSI-2 data type of RAW10.
pub const DATA_TYPE_RAW10: u32 = 0x2b;

// VICAP, MIPI channel ID0.
pub const VICAP_CTRL0: u32 = 0xfdfe_0080;
pub const VICAP_CTRL1: u32 = 0xfdfe_0084;
pub const VICAP_MIPI_CTRL: u32 = 0xfdfe_00a0;
pub const VICAP_FRAME_ADDR: [u32; 2] = [0xfdfe_00a4, 0xfdfe_00a8];
pub const VICAP_FRAME_STRIDE: [u32; 2] = [0xfdfe_00b4, 0xfdfe_00b8];
pub const VICAP_INTEN: u32 = 0xfdfe_0124;
pub const VICAP_INTSTAT: u32 = 0xfdfe_0128;
pub const VICAP_LINE_COUNTER: u32 = 0xfdfe_0134;
pub const VICAP_FRAME_NUMBERS: u32 = 0xfdfe_014c;
pub const CTRL0_ENABLE: u32 = bit(0);
pub const CTRL0_RAW10: u32 = 1 << 1;
pub const CTRL0_PACKED: u32 = bit(6);
pub const CTRL0_DATA_TYPE_SHIFT: u32 = 10;
pub const MIPI_CTRL_DMA_IDLE: u32 = bit(16);
pub const STRIDE_MAX: u32 = 0xf_ffff;

/// The write-1-to-clear bits of INTSTAT. The bits above are plain or reserved: never write 1 there.
pub const INT_ACK_MASK: u32 = 0x001f_ffff;
pub const INT_FRAME_START: [u32; 2] = [bit(0), bit(1)];
pub const INT_FRAME_END: [u32; 2] = [bit(8), bit(9)];
/// DMA FIFO, configuration FIFO and receive FIFO overflow, and bandwidth too low.
pub const INT_ERRORS: u32 = bit(16) | bit(18) | bit(19) | bit(20);
/// Start and end of both ID0 frames, and the errors.
pub const INT_ENABLE: u32 = 0x0303 | INT_ERRORS;

// The VICAP's own MMU.
pub const MMU_TABLE: u32 = 0xfdfe_0800;
pub const MMU_STATUS: u32 = 0xfdfe_0804;
pub const MMU_COMMAND: u32 = 0xfdfe_0808;
/// The device address that faulted. Provisional, as in the specification.
pub const MMU_FAULT_ADDRESS: u32 = 0xfdfe_080c;
pub const MMU_INT_MASK: u32 = 0xfdfe_081c;
pub const MMU_PAGING: u32 = bit(0);
pub const MMU_FAULT: u32 = bit(1);
pub const MMU_STALLED: u32 = bit(2);
pub const MMU_HEALTH_MASK: u32 = MMU_PAGING | MMU_FAULT | MMU_STALLED;
pub const MMU_CMD_PAGING_ON: u32 = 0;
pub const MMU_CMD_PAGING_OFF: u32 = 1;
pub const MMU_CMD_STALL: u32 = 2;
pub const MMU_CMD_END_STALL: u32 = 3;
pub const MMU_CMD_DROP_CACHE: u32 = 4;
