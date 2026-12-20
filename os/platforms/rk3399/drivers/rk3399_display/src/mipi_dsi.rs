//! The RK3399's MIPI-DSI host (Synopsys DesignWare core at 0xff96_0000) with its internal D-PHY,
//! and the board's panel: a Jadard JD9365 driving a 1024x600 IPS glass, 4 lanes, RGB888, video
//! burst mode.
//!
//! Bring-up order: the D-PHY's PLL for the lane rate (through the PHY test interface), the host's
//! command-mode settings, the panel reset, the panel's init table (DCS short writes in low-power
//! command mode), sleep out and display on, then video mode. The init values, delays, flags and
//! timing are the panel's facts as the board's device tree describes them.

use crate::board::{DisplayBoard, Timing, BACKLIGHT_EN, BACKLIGHT_PERIOD_NS, PANEL_RESET};
use crate::mmio::{hiword, poll};
use makepad_os_core::drv::{Clock, Mmio};

pub const DSI_BASE: u64 = 0xff96_0000;
pub const GRF_BASE: u64 = 0xff77_0000;

pub mod reg {
    pub const VERSION: u32 = 0x00;
    pub const PWR_UP: u32 = 0x04;
    pub const CLKMGR_CFG: u32 = 0x08;
    pub const DPI_VCID: u32 = 0x0c;
    pub const DPI_COLOR_CODING: u32 = 0x10;
    pub const DPI_CFG_POL: u32 = 0x14;
    pub const DPI_LP_CMD_TIM: u32 = 0x18;
    pub const PCKHDL_CFG: u32 = 0x2c;
    pub const GEN_VCID: u32 = 0x30;
    pub const MODE_CFG: u32 = 0x34;
    pub const VID_MODE_CFG: u32 = 0x38;
    pub const VID_PKT_SIZE: u32 = 0x3c;
    pub const VID_NUM_CHUNKS: u32 = 0x40;
    pub const VID_NULL_SIZE: u32 = 0x44;
    pub const VID_HSA_TIME: u32 = 0x48;
    pub const VID_HBP_TIME: u32 = 0x4c;
    pub const VID_HLINE_TIME: u32 = 0x50;
    pub const VID_VSA_LINES: u32 = 0x54;
    pub const VID_VBP_LINES: u32 = 0x58;
    pub const VID_VFP_LINES: u32 = 0x5c;
    pub const VID_VACTIVE_LINES: u32 = 0x60;
    pub const CMD_MODE_CFG: u32 = 0x68;
    pub const GEN_HDR: u32 = 0x6c;
    pub const GEN_PLD_DATA: u32 = 0x70;
    pub const CMD_PKT_STATUS: u32 = 0x74;
    pub const TO_CNT_CFG: u32 = 0x78;
    pub const BTA_TO_CNT: u32 = 0x8c;
    pub const LPCLK_CTRL: u32 = 0x94;
    pub const PHY_TMR_LPCLK_CFG: u32 = 0x98;
    pub const PHY_TMR_CFG: u32 = 0x9c;
    pub const PHY_RSTZ: u32 = 0xa0;
    pub const PHY_IF_CFG: u32 = 0xa4;
    pub const PHY_STATUS: u32 = 0xb0;
    pub const PHY_TST_CTRL0: u32 = 0xb4;
    pub const PHY_TST_CTRL1: u32 = 0xb8;
    pub const INT_ST0: u32 = 0xbc;
    pub const INT_ST1: u32 = 0xc0;
    pub const INT_MSK0: u32 = 0xc4;
    pub const INT_MSK1: u32 = 0xc8;
    /// GRF: DSI0's VOP select (bit 0: 0 = VOPB, 1 = VOPL) and its D-PHY lane controls.
    pub const GRF_SOC_CON20: u32 = 0x6250;
    pub const GRF_SOC_CON22: u32 = 0x6258;
}

pub mod bits {
    pub const GEN_CMD_EMPTY: u32 = 1 << 0;
    pub const GEN_CMD_FULL: u32 = 1 << 1;
    pub const GEN_PLD_W_EMPTY: u32 = 1 << 2;
    pub const GEN_PLD_W_FULL: u32 = 1 << 3;
    pub const PHY_LOCK: u32 = 1 << 0;
    pub const PHY_STOPSTATE_CLK: u32 = 1 << 2;
    pub const PHY_SHUTDOWNZ: u32 = 1 << 0;
    pub const PHY_RSTZ: u32 = 1 << 1;
    pub const PHY_ENABLECLK: u32 = 1 << 2;
    pub const PHY_TESTCLR: u32 = 1 << 0;
    pub const PHY_TESTCLK: u32 = 1 << 1;
    pub const PHY_TESTEN: u32 = 1 << 16;
    pub const TXREQUESTCLKHS: u32 = 1 << 0;
    pub const BTA_EN: u32 = 1 << 2;
    pub const EOTP_TX_EN: u32 = 1 << 0;
    /// VID_MODE_CFG: burst mode, every low-power window allowed, LP command transfers in video mode.
    pub const VID_MODE_BURST: u32 = 2;
    pub const VID_LP_ALL: u32 = 0x3f00;
    pub const VID_LP_CMD_EN: u32 = 1 << 15;
    /// CMD_MODE_CFG: every command type in low power.
    pub const CMD_MODE_ALL_LP: u32 = 0x010f_7f00;
    pub const COLOR_CODING_24BIT: u32 = 5;
    pub const POL_HSYNC_LOW: u32 = 1 << 2;
    pub const POL_VSYNC_LOW: u32 = 1 << 1;
}

/// DSI packet data types.
pub mod dt {
    pub const DCS_SHORT_WRITE_0: u8 = 0x05;
    pub const DCS_SHORT_WRITE_1: u8 = 0x15;
    pub const DCS_LONG_WRITE: u8 = 0x39;
    pub const GENERIC_LONG_WRITE: u8 = 0x29;
}

/// DCS commands.
pub mod dcs {
    pub const EXIT_SLEEP_MODE: u8 = 0x11;
    pub const ENTER_SLEEP_MODE: u8 = 0x10;
    pub const SET_DISPLAY_ON: u8 = 0x29;
    pub const SET_DISPLAY_OFF: u8 = 0x28;
    pub const SET_TEAR_OFF: u8 = 0x34;
}

/// A short packet header: data type, two data bytes, virtual channel 0.
pub const fn short_header(dtype: u8, d0: u8, d1: u8) -> u32 {
    dtype as u32 | (d0 as u32) << 8 | (d1 as u32) << 16
}

/// A long packet header: data type and payload word count.
pub const fn long_header(dtype: u8, len: u16) -> u32 {
    dtype as u32 | (len as u32) << 8
}

// --- D-PHY ------------------------------------------------------------------------------------------

pub const PHY_REF_HZ: u64 = 24_000_000;

/// Lane-rate ranges (upper bound in Mbit/s) and the D-PHY's `hsfreqrange` code for each.
pub const HSFREQ_RANGES: [(u32, u8); 39] = [
    (90, 0x00), (100, 0x10), (110, 0x20), (130, 0x01), (140, 0x11), (150, 0x21), (170, 0x02), (180, 0x12), (200, 0x22), (220, 0x03),
    (240, 0x13), (250, 0x23), (270, 0x04), (300, 0x14), (330, 0x05), (360, 0x15), (400, 0x25), (450, 0x06), (500, 0x16), (550, 0x07),
    (600, 0x17), (650, 0x08), (700, 0x18), (750, 0x09), (800, 0x19), (850, 0x29), (900, 0x39), (950, 0x0a), (1000, 0x1a), (1050, 0x2a),
    (1100, 0x3a), (1150, 0x0b), (1200, 0x1b), (1250, 0x2b), (1300, 0x3b), (1350, 0x0c), (1400, 0x1c), (1450, 0x2c), (1500, 0x3c),
];

/// D-PHY test-interface codes.
pub mod tc {
    pub const PLL_INPUT_DIV: u8 = 0x17;
    pub const PLL_LOOP_DIV: u8 = 0x18;
    pub const PLL_DIV_CTRL: u8 = 0x19;
    pub const HS_FREQ_RANGE: u8 = 0x44;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhyPll {
    pub prediv: u32,
    pub fbdiv: u32,
    pub lane_mbps: u32,
    pub hsfreq: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DsiError {
    /// The lane rate is outside 80..1500 Mbit/s.
    LaneRate,
    PhyNoLock,
    /// The command FIFO did not drain (panel not acknowledging, PHY stuck).
    CmdTimeout,
    PayloadTooLong,
}

/// Lane rate for a mode: the pixel stream plus 25 % for burst blanking, rounded up to a PLL step.
pub fn phy_pll(t: &Timing, lanes: u32, bpp: u32) -> Result<PhyPll, DsiError> {
    let target_mbps = (t.pixel_hz * u64::from(bpp) / u64::from(lanes)).div_ceil(1_000_000) * 5 / 4;
    if !(80..=1500).contains(&target_mbps) {
        return Err(DsiError::LaneRate);
    }
    // Smallest PLL output at or above the target; on a tie the smaller input divider.
    let mut best: Option<(u64, u32, u32)> = None;
    for prediv in 1..=6u32 {
        let fb = (target_mbps * 1_000_000 * u64::from(prediv)).div_ceil(PHY_REF_HZ) as u32;
        let out = PHY_REF_HZ * u64::from(fb) / u64::from(prediv) / 1_000_000;
        if (12..=1000).contains(&fb) && best.is_none_or(|b| out < b.0) {
            best = Some((out, prediv, fb));
        }
    }
    let (out, prediv, fbdiv) = best.ok_or(DsiError::LaneRate)?;
    let hsfreq = HSFREQ_RANGES.iter().find(|r| out as u32 <= r.0).map(|r| r.1).ok_or(DsiError::LaneRate)?;
    Ok(PhyPll { prediv, fbdiv, lane_mbps: out as u32, hsfreq })
}

/// A count of pixels as lane byte clock cycles.
pub const fn lbcc(pixels: u32, lane_mbps: u32, pixel_hz: u64) -> u32 {
    (pixels as u64 * lane_mbps as u64 * 1_000_000 / 8 / pixel_hz) as u32
}

// --- the panel --------------------------------------------------------------------------------------

/// JD9365 init table: DCS short writes `(register, value)`; `0xe0` selects the register page.
pub const JD9365_INIT: [(u8, u8); 196] = [
    (0xe0, 0x00), (0xe1, 0x93), (0xe2, 0x65), (0xe3, 0xf8), (0x80, 0x03), (0xe0, 0x01), (0x00, 0x00), (0x01, 0x25),
    (0x03, 0x00), (0x04, 0x30), (0x0c, 0x74), (0x17, 0x00), (0x18, 0xc7), (0x19, 0x01), (0x1a, 0x00), (0x1b, 0xc7),
    (0x1c, 0x01), (0x24, 0xfe), (0x37, 0x19), (0x35, 0x28), (0x38, 0x05), (0x39, 0x08), (0x3a, 0x12), (0x3c, 0x7e),
    (0x3d, 0xff), (0x3e, 0xff), (0x3f, 0x7f), (0x40, 0x06), (0x41, 0xa0), (0x43, 0x1e), (0x44, 0x0b), (0x55, 0x02),
    (0x57, 0x6a), (0x59, 0x0a), (0x5a, 0x2e), (0x5b, 0x1a), (0x5c, 0x15), (0x5d, 0x7f), (0x5e, 0x61), (0x5f, 0x50),
    (0x60, 0x43), (0x61, 0x3f), (0x62, 0x32), (0x63, 0x35), (0x64, 0x1f), (0x65, 0x38), (0x66, 0x36), (0x67, 0x36),
    (0x68, 0x54), (0x69, 0x42), (0x6a, 0x48), (0x6b, 0x39), (0x6c, 0x34), (0x6d, 0x26), (0x6e, 0x14), (0x6f, 0x02),
    (0x70, 0x7f), (0x71, 0x61), (0x72, 0x50), (0x73, 0x43), (0x74, 0x3f), (0x75, 0x32), (0x76, 0x35), (0x77, 0x1f),
    (0x78, 0x38), (0x79, 0x36), (0x7a, 0x36), (0x7b, 0x54), (0x7c, 0x42), (0x7d, 0x48), (0x7e, 0x39), (0x7f, 0x34),
    (0x80, 0x26), (0x81, 0x14), (0x82, 0x02), (0xe0, 0x02), (0x00, 0x52), (0x01, 0x5f), (0x02, 0x5f), (0x03, 0x50),
    (0x04, 0x77), (0x05, 0x57), (0x06, 0x5f), (0x07, 0x4e), (0x08, 0x4c), (0x09, 0x5f), (0x0a, 0x4a), (0x0b, 0x48),
    (0x0c, 0x5f), (0x0d, 0x46), (0x0e, 0x44), (0x0f, 0x40), (0x10, 0x5f), (0x11, 0x5f), (0x12, 0x5f), (0x13, 0x5f),
    (0x14, 0x5f), (0x15, 0x5f), (0x16, 0x53), (0x17, 0x5f), (0x18, 0x5f), (0x19, 0x51), (0x1a, 0x77), (0x1b, 0x57),
    (0x1c, 0x5f), (0x1d, 0x4f), (0x1e, 0x4d), (0x1f, 0x5f), (0x20, 0x4b), (0x21, 0x49), (0x22, 0x5f), (0x23, 0x47),
    (0x24, 0x45), (0x25, 0x41), (0x26, 0x5f), (0x27, 0x5f), (0x28, 0x5f), (0x29, 0x5f), (0x2a, 0x5f), (0x2b, 0x5f),
    (0x2c, 0x13), (0x2d, 0x1f), (0x2e, 0x1f), (0x2f, 0x01), (0x30, 0x17), (0x31, 0x17), (0x32, 0x1f), (0x33, 0x0d),
    (0x34, 0x0f), (0x35, 0x1f), (0x36, 0x05), (0x37, 0x07), (0x38, 0x1f), (0x39, 0x09), (0x3a, 0x0b), (0x3b, 0x11),
    (0x3c, 0x1f), (0x3d, 0x1f), (0x3e, 0x1f), (0x3f, 0x1f), (0x40, 0x1f), (0x41, 0x1f), (0x42, 0x12), (0x43, 0x1f),
    (0x44, 0x1f), (0x45, 0x00), (0x46, 0x17), (0x47, 0x17), (0x48, 0x1f), (0x49, 0x0c), (0x4a, 0x0e), (0x4b, 0x1f),
    (0x4c, 0x04), (0x4d, 0x06), (0x4e, 0x1f), (0x4f, 0x08), (0x50, 0x0a), (0x51, 0x10), (0x52, 0x1f), (0x53, 0x1f),
    (0x54, 0x1f), (0x55, 0x1f), (0x56, 0x1f), (0x57, 0x1f), (0x58, 0x40), (0x5b, 0x10), (0x5c, 0x06), (0x5d, 0x40),
    (0x5e, 0x00), (0x5f, 0x00), (0x60, 0x40), (0x61, 0x03), (0x62, 0x04), (0x63, 0x6c), (0x64, 0x6c), (0x65, 0x75),
    (0x66, 0x08), (0x67, 0xb4), (0x68, 0x08), (0x69, 0x6c), (0x6a, 0x6c), (0x6b, 0x0c), (0x6d, 0x00), (0x6e, 0x00),
    (0x6f, 0x88), (0x75, 0xbb), (0x76, 0x00), (0x77, 0x05), (0x78, 0x2a), (0xe0, 0x04), (0x00, 0x0e), (0x02, 0xb3),
    (0x09, 0x61), (0x0e, 0x48), (0xe0, 0x00), (0x35, 0x00),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PanelDelays {
    pub prepare_ms: u32,
    pub reset_ms: u32,
    pub init_ms: u32,
    pub enable_ms: u32,
    pub unprepare_ms: u32,
    pub sleep_out_ms: u32,
    pub display_on_ms: u32,
    pub display_off_ms: u32,
    pub sleep_in_ms: u32,
}

pub const JD9365_DELAYS: PanelDelays = PanelDelays { prepare_ms: 10, reset_ms: 20, init_ms: 10, enable_ms: 120, unprepare_ms: 120, sleep_out_ms: 150, display_on_ms: 50, display_off_ms: 50, sleep_in_ms: 100 };

pub const LANES: u32 = 4;
pub const BPP: u32 = 24;
const MS: u64 = 1_000_000;

pub struct Dsi<M: Mmio, G: Mmio> {
    pub m: M,
    pub grf: G,
    pll: Option<PhyPll>,
}

impl<M: Mmio, G: Mmio> Dsi<M, G> {
    pub fn new(m: M, grf: G) -> Self {
        Self { m, grf, pll: None }
    }

    pub fn version(&self) -> u32 {
        self.m.r32(reg::VERSION)
    }

    /// One D-PHY test-interface write: code with TESTEN on a falling TESTCLK, data on the next.
    pub fn phy_write(&self, code: u8, data: u8) {
        self.m.w32(reg::PHY_TST_CTRL0, bits::PHY_TESTCLK);
        self.m.w32(reg::PHY_TST_CTRL1, bits::PHY_TESTEN | u32::from(code));
        self.m.w32(reg::PHY_TST_CTRL0, 0);
        self.m.w32(reg::PHY_TST_CTRL1, u32::from(data));
        self.m.w32(reg::PHY_TST_CTRL0, bits::PHY_TESTCLK);
        self.m.w32(reg::PHY_TST_CTRL0, 0);
    }

    /// Host in command mode, D-PHY PLL locked, clock lane ready. `lcdc_lit` routes VOPL to DSI0.
    pub fn init_host(&mut self, clock: &impl Clock, t: &Timing, lcdc_lit: bool) -> Result<PhyPll, DsiError> {
        let pll = phy_pll(t, LANES, BPP)?;
        self.grf.w32(reg::GRF_SOC_CON20, hiword(1, lcdc_lit as u32));
        self.grf.w32(reg::GRF_SOC_CON22, hiword(0xffff, 0));

        self.m.w32(reg::PWR_UP, 0);
        // Escape clock at most 20 MHz from the lane byte clock; timeout clock divider 10.
        let esc_div = pll.lane_mbps.div_ceil(8 * 20);
        self.m.w32(reg::CLKMGR_CFG, 10 << 8 | esc_div);
        self.m.w32(reg::DPI_VCID, 0);
        self.m.w32(reg::DPI_COLOR_CODING, bits::COLOR_CODING_24BIT);
        let pol = if t.hsync_high { 0 } else { bits::POL_HSYNC_LOW } | if t.vsync_high { 0 } else { bits::POL_VSYNC_LOW };
        self.m.w32(reg::DPI_CFG_POL, pol);
        self.m.w32(reg::DPI_LP_CMD_TIM, 4 << 16 | 4);
        // No EoT packets (the panel's flags), bus turn-around for reads.
        self.m.w32(reg::PCKHDL_CFG, bits::BTA_EN);
        self.m.w32(reg::GEN_VCID, 0);
        self.m.w32(reg::MODE_CFG, 1);
        self.m.w32(reg::CMD_MODE_CFG, bits::CMD_MODE_ALL_LP);
        self.set_video_timing(t, &pll);
        self.m.w32(reg::TO_CNT_CFG, 1000 << 16 | 1000);
        self.m.w32(reg::BTA_TO_CNT, 0xd00);
        self.m.w32(reg::PHY_TMR_LPCLK_CFG, 0x40 << 16 | 0x40);
        self.m.w32(reg::PHY_TMR_CFG, 0x40 << 24 | 0x40 << 16 | 10_000);
        self.m.w32(reg::PHY_IF_CFG, 0x20 << 8 | (LANES - 1));
        self.m.w32(reg::INT_MSK0, 0);
        self.m.w32(reg::INT_MSK1, 0);

        // D-PHY PLL.
        self.m.w32(reg::PHY_RSTZ, 0);
        self.m.w32(reg::PHY_TST_CTRL0, bits::PHY_TESTCLR);
        self.m.w32(reg::PHY_TST_CTRL0, 0);
        self.phy_write(tc::HS_FREQ_RANGE, pll.hsfreq << 1);
        self.phy_write(tc::PLL_DIV_CTRL, 0x30);
        self.phy_write(tc::PLL_INPUT_DIV, (pll.prediv - 1) as u8);
        let fb = pll.fbdiv - 1;
        self.phy_write(tc::PLL_LOOP_DIV, (fb & 0x1f) as u8);
        self.phy_write(tc::PLL_LOOP_DIV, 0x80 | (fb >> 5) as u8);
        self.m.w32(reg::PHY_RSTZ, bits::PHY_ENABLECLK | bits::PHY_RSTZ | bits::PHY_SHUTDOWNZ);
        let ok = poll(clock, 10 * MS, 100_000, || {
            let s = self.m.r32(reg::PHY_STATUS);
            s & bits::PHY_LOCK != 0 && s & bits::PHY_STOPSTATE_CLK != 0
        });
        if !ok {
            return Err(DsiError::PhyNoLock);
        }
        self.m.w32(reg::PWR_UP, 1);
        self.pll = Some(pll);
        Ok(pll)
    }

    fn set_video_timing(&self, t: &Timing, pll: &PhyPll) {
        let r = pll.lane_mbps;
        self.m.w32(reg::VID_PKT_SIZE, t.hactive);
        self.m.w32(reg::VID_NUM_CHUNKS, 0);
        self.m.w32(reg::VID_NULL_SIZE, 0);
        self.m.w32(reg::VID_HSA_TIME, lbcc(t.hsync, r, t.pixel_hz));
        self.m.w32(reg::VID_HBP_TIME, lbcc(t.hbp, r, t.pixel_hz));
        self.m.w32(reg::VID_HLINE_TIME, lbcc(t.htotal(), r, t.pixel_hz));
        self.m.w32(reg::VID_VSA_LINES, t.vsync);
        self.m.w32(reg::VID_VBP_LINES, t.vbp);
        self.m.w32(reg::VID_VFP_LINES, t.vfp);
        self.m.w32(reg::VID_VACTIVE_LINES, t.vactive);
    }

    fn wait_status(&self, clock: &impl Clock, cond: impl Fn(u32) -> bool) -> Result<(), DsiError> {
        if poll(clock, 20 * MS, 10_000, || cond(self.m.r32(reg::CMD_PKT_STATUS))) {
            Ok(())
        } else {
            Err(DsiError::CmdTimeout)
        }
    }

    /// Sends a short packet and waits until it left the FIFO.
    pub fn short_write(&self, clock: &impl Clock, dtype: u8, d0: u8, d1: u8) -> Result<(), DsiError> {
        self.wait_status(clock, |s| s & bits::GEN_CMD_FULL == 0)?;
        self.m.w32(reg::GEN_HDR, short_header(dtype, d0, d1));
        self.wait_status(clock, |s| s & bits::GEN_CMD_EMPTY != 0)
    }

    /// A DCS write of any length: short packets for 0 and 1 parameters, a long packet above.
    pub fn dcs_write(&self, clock: &impl Clock, cmd: u8, params: &[u8]) -> Result<(), DsiError> {
        match params {
            [] => self.short_write(clock, dt::DCS_SHORT_WRITE_0, cmd, 0),
            [p] => self.short_write(clock, dt::DCS_SHORT_WRITE_1, cmd, *p),
            _ => self.long_write(clock, dt::DCS_LONG_WRITE, cmd, params),
        }
    }

    fn long_write(&self, clock: &impl Clock, dtype: u8, first: u8, rest: &[u8]) -> Result<(), DsiError> {
        let len = rest.len() + 1;
        if len > 0xffff {
            return Err(DsiError::PayloadTooLong);
        }
        let byte = |i: usize| if i == 0 { first } else { rest.get(i - 1).copied().unwrap_or(0) };
        for w in (0..len).step_by(4) {
            self.wait_status(clock, |s| s & bits::GEN_PLD_W_FULL == 0)?;
            self.m.w32(reg::GEN_PLD_DATA, u32::from_le_bytes([byte(w), byte(w + 1), byte(w + 2), byte(w + 3)]));
        }
        self.wait_status(clock, |s| s & bits::GEN_CMD_FULL == 0)?;
        self.m.w32(reg::GEN_HDR, long_header(dtype, len as u16));
        self.wait_status(clock, |s| s & bits::GEN_CMD_EMPTY != 0 && s & bits::GEN_PLD_W_EMPTY != 0)
    }

    /// Switches from command mode to burst video mode with the clock lane in HS.
    pub fn video_mode(&self) {
        self.m.w32(reg::PWR_UP, 0);
        self.m.w32(reg::LPCLK_CTRL, bits::TXREQUESTCLKHS);
        self.m.w32(reg::VID_MODE_CFG, bits::VID_MODE_BURST | bits::VID_LP_ALL | bits::VID_LP_CMD_EN);
        self.m.w32(reg::MODE_CFG, 0);
        self.m.w32(reg::PWR_UP, 1);
    }

    pub fn command_mode(&self) {
        self.m.w32(reg::PWR_UP, 0);
        self.m.w32(reg::MODE_CFG, 1);
        self.m.w32(reg::LPCLK_CTRL, 0);
        self.m.w32(reg::PWR_UP, 1);
    }

    /// Pending host errors (INT_ST0/1 clear on read).
    pub fn errors(&self) -> (u32, u32) {
        (self.m.r32(reg::INT_ST0), self.m.r32(reg::INT_ST1))
    }
}

/// The panel's power-on: reset, init table, sleep out, display on, video mode, backlight.
pub fn panel_on<M: Mmio, G: Mmio, B: DisplayBoard>(dsi: &mut Dsi<M, G>, board: &mut B, clock: &impl Clock, brightness_permille: u32) -> Result<PhyPll, DsiError> {
    let d = JD9365_DELAYS;
    board.set_gpio(BACKLIGHT_EN, false);
    board.set_pwm(BACKLIGHT_PERIOD_NS, 0);
    // Reset is active low: assert, let the supply settle, hold, release, wait for the controller.
    board.set_gpio(PANEL_RESET, false);
    clock.wait(u64::from(d.prepare_ms) * MS);
    clock.wait(u64::from(d.reset_ms) * MS);
    board.set_gpio(PANEL_RESET, true);
    clock.wait(u64::from(d.init_ms) * MS);

    let pll = dsi.init_host(clock, &Timing::PANEL_1024X600, true)?;
    for &(r, v) in &JD9365_INIT {
        dsi.short_write(clock, dt::DCS_SHORT_WRITE_1, r, v)?;
    }
    dsi.short_write(clock, dt::DCS_SHORT_WRITE_0, dcs::EXIT_SLEEP_MODE, 0)?;
    clock.wait(u64::from(d.sleep_out_ms) * MS);
    dsi.short_write(clock, dt::DCS_SHORT_WRITE_0, dcs::SET_DISPLAY_ON, 0)?;
    clock.wait(u64::from(d.display_on_ms) * MS);

    dsi.video_mode();
    clock.wait(u64::from(d.enable_ms) * MS);
    set_backlight(board, brightness_permille);
    Ok(pll)
}

pub fn set_backlight<B: DisplayBoard>(board: &mut B, permille: u32) {
    let p = permille.min(1000);
    board.set_pwm(BACKLIGHT_PERIOD_NS, BACKLIGHT_PERIOD_NS / 1000 * p);
    board.set_gpio(BACKLIGHT_EN, p > 0);
}

/// Backlight off, display off, sleep in, reset held.
pub fn panel_off<M: Mmio, G: Mmio, B: DisplayBoard>(dsi: &mut Dsi<M, G>, board: &mut B, clock: &impl Clock) -> Result<(), DsiError> {
    let d = JD9365_DELAYS;
    set_backlight(board, 0);
    dsi.command_mode();
    dsi.short_write(clock, dt::DCS_SHORT_WRITE_0, dcs::SET_DISPLAY_OFF, 0)?;
    clock.wait(u64::from(d.display_off_ms) * MS);
    dsi.short_write(clock, dt::DCS_SHORT_WRITE_0, dcs::ENTER_SLEEP_MODE, 0)?;
    clock.wait(u64::from(d.sleep_in_ms) * MS);
    board.set_gpio(PANEL_RESET, false);
    clock.wait(u64::from(d.unprepare_ms) * MS);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::Pin;
    use crate::mmio::sim::{FakeClock, RegSim};
    use alloc::vec::Vec;

    struct Board<'a> {
        events: Vec<(u64, &'static str, u32)>,
        clock: &'a FakeClock,
    }

    impl DisplayBoard for Board<'_> {
        fn set_gpio(&mut self, pin: Pin, high: bool) {
            let name = if pin == PANEL_RESET { "reset" } else { "bl_en" };
            self.events.push((self.clock.now.get() / MS, name, high as u32));
        }
        fn set_pwm(&mut self, _period: u32, duty: u32) {
            self.events.push((self.clock.now.get() / MS, "pwm", duty));
        }
        fn set_dclk(&mut self, _vop: u8, hz: u64) -> u64 {
            hz
        }
    }

    fn ready_dsi() -> RegSim {
        let s = RegSim::new();
        s.set(reg::CMD_PKT_STATUS, bits::GEN_CMD_EMPTY | bits::GEN_PLD_W_EMPTY);
        s.set(reg::PHY_STATUS, bits::PHY_LOCK | bits::PHY_STOPSTATE_CLK);
        s
    }

    #[test]
    fn pll_and_lane_timing_for_the_panel() {
        let pll = phy_pll(&Timing::PANEL_1024X600, 4, 24).unwrap();
        assert_eq!(pll, PhyPll { prediv: 4, fbdiv: 85, lane_mbps: 510, hsfreq: 0x07 }, "68 MHz x 24 / 4 x 1.25 = 510 Mbit/s");
        assert_eq!((lbcc(20, 510, 68_000_000), lbcc(1084, 510, 68_000_000)), (18, 1016));
        let hdmi_like = Timing { pixel_hz: 400_000_000, ..Timing::PANEL_1024X600 };
        assert_eq!(phy_pll(&hdmi_like, 4, 24), Err(DsiError::LaneRate), "3 Gbit/s per lane is beyond the D-PHY");
        assert_eq!(short_header(0x15, 0xe1, 0x93), 0x0093_e115);
        assert_eq!(long_header(0x39, 5), 0x0539);
    }

    #[test]
    fn init_table_pages_and_first_words() {
        let pages: Vec<u8> = JD9365_INIT.iter().filter(|p| p.0 == 0xe0).map(|p| p.1).collect();
        assert_eq!(pages, vec![0, 1, 2, 4, 0], "page blocks 0, 1, 2, 4, then back to 0");
        assert_eq!(&JD9365_INIT[..5], &[(0xe0, 0), (0xe1, 0x93), (0xe2, 0x65), (0xe3, 0xf8), (0x80, 0x03)], "page 0 unlock");
        assert_eq!(JD9365_INIT[195], (0x35, 0x00), "tearing effect line on, last");
    }

    #[test]
    fn panel_on_sends_the_table_with_the_documented_delays() {
        let s = ready_dsi();
        let grf = RegSim::new();
        let mut dsi = Dsi::new(s.clone(), grf.clone());
        let clock = FakeClock::default();
        let mut board = Board { events: Vec::new(), clock: &clock };
        let pll = panel_on(&mut dsi, &mut board, &clock, 800).unwrap();
        assert_eq!(pll.lane_mbps, 510);
        let hdrs: Vec<u32> = s.writes().into_iter().filter(|w| w.0 == reg::GEN_HDR).map(|w| w.1).collect();
        assert_eq!(hdrs.len(), 198, "196 table writes, sleep out, display on");
        assert_eq!(hdrs[1], 0x0093_e115);
        assert_eq!(&hdrs[196..], &[0x1105, 0x2905]);
        assert_eq!(grf.get(reg::GRF_SOC_CON20), 0x0001_0001, "VOPL drives DSI0");
        assert_eq!((s.get(reg::PHY_IF_CFG), s.get(reg::VID_HLINE_TIME), s.get(reg::VID_PKT_SIZE)), (0x2003, 1016, 1024));
        assert_eq!((s.get(reg::MODE_CFG), s.get(reg::VID_MODE_CFG), s.get(reg::PWR_UP)), (0, 0xbf02, 1), "burst video mode, powered");
        assert_eq!(s.get(reg::DPI_CFG_POL), 0x6, "active-low syncs");
        // Reset low 0 ms, high after 30 ms; backlight after 10 + 150 + 50 + 120 ms more.
        let ev = &board.events;
        assert_eq!(&ev[..4], &[(0, "bl_en", 0), (0, "pwm", 0), (0, "reset", 0), (30, "reset", 1)]);
        let bl = ev.iter().find(|e| e.1 == "pwm" && e.2 > 0).unwrap();
        assert_eq!(*bl, (360, "pwm", 20_000), "80 % of 25 us, after the enable delay");
        assert_eq!(ev.last(), Some(&(360, "bl_en", 1)));
    }

    #[test]
    fn phy_writes_lock_failure_long_dcs_and_off() {
        let s = ready_dsi();
        let mut dsi = Dsi::new(s.clone(), RegSim::new());
        dsi.phy_write(0x44, 0x0e);
        assert_eq!(s.writes(), vec![(0xb4, 2), (0xb8, 0x1_0044), (0xb4, 0), (0xb8, 0x0e), (0xb4, 2), (0xb4, 0)], "test-interface handshake");
        let clock = FakeClock::default();
        s.clear_log();
        dsi.dcs_write(&clock, 0x2a, &[0x00, 0x00, 0x03, 0xff]).unwrap();
        assert_eq!(s.writes(), vec![(reg::GEN_PLD_DATA, 0x0300_002a), (reg::GEN_PLD_DATA, 0xff), (reg::GEN_HDR, 0x0539)], "long DCS write");

        let mut board = Board { events: Vec::new(), clock: &clock };
        let t0 = clock.now.get();
        panel_off(&mut dsi, &mut board, &clock).unwrap();
        assert_eq!((clock.now.get() - t0) / MS, 50 + 100 + 120);
        assert_eq!(board.events.last().map(|e| (e.1, e.2)), Some(("reset", 0)), "reset held at the end");
        assert_eq!(s.get(reg::MODE_CFG), 1, "back in command mode");

        s.set(reg::PHY_STATUS, 0);
        assert_eq!(dsi.init_host(&clock, &Timing::PANEL_1024X600, true), Err(DsiError::PhyNoLock));
        s.set(reg::CMD_PKT_STATUS, bits::GEN_CMD_FULL);
        assert_eq!(dsi.short_write(&clock, dt::DCS_SHORT_WRITE_0, dcs::SET_DISPLAY_ON, 0), Err(DsiError::CmdTimeout));
    }
}
