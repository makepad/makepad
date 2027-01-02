//! The RK3399's HDMI transmitter (Synopsys DesignWare HDMI TX at 0xff94_0000) and its TMDS PHY.
//!
//! The core's registers are bytes, spaced 4 bytes apart on this SoC (`offset = reg * 4`). This
//! module covers what a desktop output needs: hot-plug detection, EDID over the core's DDC master
//! (parsed by `makepad_os_core::edid`), the frame composer for a progressive RGB 4:4:4 8-bit mode
//! (default CEA 1920x1080@60), and the TMDS PHY bring-up through the PHY's I2C master.
//!
//! The DDC master is register-style: one transaction writes a slave register address and one
//! data byte, or writes an address and reads one or eight bytes back (with an E-DDC segment pointer in
//! hardware). [`HdmiDdc`] offers exactly that as a `DdcBus`, which covers EDID; a DDC/CI
//! message (a 5 or 7 byte write, a plain 11 byte read) does not fit it and is refused with
//! `DdcError::BusIo` rather than split into transactions a monitor would misread.
//!
//! The PHY's PLL settings follow the pixel clock, its driver settings (termination, swing) the
//! board's routing; they come in as a [`TmdsPhyConfig`] the board supplies for each pixel clock.
//! [`RK3399_TMDS_PHY`] has the SoC's PLL settings with a driver for a 50 ohm board.
//!
//! The link runs in DVI mode: RGB pixels alone, no data islands, so no InfoFrame is owed.

use crate::board::{Pin, Timing};
use crate::mmio::poll;
use makepad_os_core::ddc_ci::{DdcBus, DdcError};
use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_core::edid::{edid_total_blocks, parse_edid_blocks, DisplayMode, EdidError, ParsedEdid, MAX_EDID_BLOCKS};

pub const HDMI_BASE: u64 = 0xff94_0000;

pub mod reg {
    pub const DESIGN_ID: u32 = 0x0000;
    pub const REVISION_ID: u32 = 0x0001;
    pub const PRODUCT_ID0: u32 = 0x0002;
    pub const PRODUCT_ID1: u32 = 0x0003;
    /// The PHY generation: 0xf2 / 0xe2 HDMI 3D TX, 0xf3 / 0xe3 HDMI 2.0 TX.
    pub const CONFIG2_ID: u32 = 0x0006;
    pub const IH_PHY_STAT0: u32 = 0x0104;
    pub const IH_I2CM_STAT0: u32 = 0x0105;
    pub const IH_I2CMPHY_STAT0: u32 = 0x0108;
    /// IH_MUTE_FC_STAT0 .. IH_MUTE_I2CMPHY_STAT0.
    pub const IH_MUTE_FIRST: u32 = 0x0180;
    pub const IH_MUTE_LAST: u32 = 0x0188;
    pub const IH_MUTE_PHY_STAT0: u32 = 0x0184;
    pub const IH_MUTE: u32 = 0x01ff;
    pub const TX_INVID0: u32 = 0x0200;
    pub const TX_INSTUFFING: u32 = 0x0201;
    pub const VP_PR_CD: u32 = 0x0801;
    pub const VP_STUFF: u32 = 0x0802;
    pub const VP_REMAP: u32 = 0x0803;
    pub const VP_CONF: u32 = 0x0804;
    pub const FC_INVIDCONF: u32 = 0x1000;
    pub const FC_INHACTV0: u32 = 0x1001;
    pub const FC_INHACTV1: u32 = 0x1002;
    pub const FC_INHBLANK0: u32 = 0x1003;
    pub const FC_INHBLANK1: u32 = 0x1004;
    pub const FC_INVACTV0: u32 = 0x1005;
    pub const FC_INVACTV1: u32 = 0x1006;
    pub const FC_INVBLANK: u32 = 0x1007;
    pub const FC_HSYNCINDELAY0: u32 = 0x1008;
    pub const FC_HSYNCINDELAY1: u32 = 0x1009;
    pub const FC_HSYNCINWIDTH0: u32 = 0x100a;
    pub const FC_HSYNCINWIDTH1: u32 = 0x100b;
    pub const FC_VSYNCINDELAY: u32 = 0x100c;
    pub const FC_VSYNCINWIDTH: u32 = 0x100d;
    pub const FC_CTRLDUR: u32 = 0x1011;
    pub const FC_EXCTRLDUR: u32 = 0x1012;
    pub const FC_EXCTRLSPAC: u32 = 0x1013;
    pub const FC_CH0PREAM: u32 = 0x1014;
    pub const FC_CH1PREAM: u32 = 0x1015;
    pub const FC_CH2PREAM: u32 = 0x1016;
    pub const PHY_CONF0: u32 = 0x3000;
    pub const PHY_TST0: u32 = 0x3001;
    pub const PHY_STAT0: u32 = 0x3004;
    pub const PHY_MASK0: u32 = 0x3006;
    pub const PHY_POL0: u32 = 0x3007;
    pub const PHY_I2CM_SLAVE: u32 = 0x3020;
    pub const PHY_I2CM_ADDRESS: u32 = 0x3021;
    pub const PHY_I2CM_DATAO_1: u32 = 0x3022;
    pub const PHY_I2CM_DATAO_0: u32 = 0x3023;
    pub const PHY_I2CM_DATAI_1: u32 = 0x3024;
    pub const PHY_I2CM_DATAI_0: u32 = 0x3025;
    pub const PHY_I2CM_OPERATION: u32 = 0x3026;
    pub const MC_CLKDIS: u32 = 0x4001;
    pub const MC_SWRSTZ: u32 = 0x4002;
    pub const MC_FLOWCTRL: u32 = 0x4004;
    pub const MC_PHYRSTZ: u32 = 0x4005;
    pub const MC_LOCKONCLOCK: u32 = 0x4006;
    pub const MC_HEACPHY_RST: u32 = 0x4007;
    pub const I2CM_SLAVE: u32 = 0x7e00;
    pub const I2CM_ADDRESS: u32 = 0x7e01;
    pub const I2CM_DATAO: u32 = 0x7e02;
    pub const I2CM_DATAI: u32 = 0x7e03;
    pub const I2CM_OPERATION: u32 = 0x7e04;
    pub const I2CM_DIV: u32 = 0x7e07;
    pub const I2CM_SEGADDR: u32 = 0x7e08;
    pub const I2CM_SOFTRSTZ: u32 = 0x7e09;
    pub const I2CM_SEGPTR: u32 = 0x7e0a;
    // RK3399 TRM, part 2, EDDC register block (byte registers 0x7e20..=0x7e27).
    pub const I2CM_READ_BUFF0: u32 = 0x7e20;
}

pub mod bits {
    pub const PHY_HPD: u32 = 1 << 1;
    pub const PHY_TX_LOCK: u32 = 1 << 0;
    /// IH_PHY_STAT0 / IH_MUTE_PHY_STAT0: HPD change.
    pub const IH_MUTE_ALL: u32 = 0x03;
    pub const IH_PHY_HPD: u32 = 1 << 0;
    pub const I2CM_ERROR: u32 = 1 << 0;
    pub const I2CM_DONE: u32 = 1 << 1;
    pub const I2CM_OP_READ: u32 = 0x01;
    pub const I2CM_OP_READ_EXT: u32 = 0x02;
    pub const I2CM_OP_READ8: u32 = 1 << 2;
    pub const I2CM_OP_READ8_EXT: u32 = 1 << 3;
    pub const I2CM_OP_WRITE: u32 = 0x10;
    pub const PHY_I2CM_OP_READ: u32 = 0x01;
    pub const PHY_I2CM_OP_WRITE: u32 = 0x10;
    /// PHY_CONF0.
    pub const CONF0_TXPWRON: u32 = 1 << 3;
    pub const CONF0_ENHPDRXSENSE: u32 = 1 << 2;
    pub const CONF0_PDDQ: u32 = 1 << 4;
    /// SVSRET_MODEZ, active low: 0 belongs to the powered-down PHY (TRM part 2, 5.6.5 step 1),
    /// so it is 1 from before the PHY leaves reset for as long as the transmitter is on.
    pub const CONF0_SVSRET: u32 = 1 << 5;
    pub const CONF0_SELDATAENPOL: u32 = 1 << 1;
    /// PHY_CONF0 with the transmitter off: the PHY out of power-down, so its registers answer,
    /// and its HPD comparator on, without which PHY_STAT0's HPD reads 0 (TRM part 2, 5.6.2).
    pub const CONF0_IDLE: u32 = CONF0_SELDATAENPOL | CONF0_ENHPDRXSENSE;
    /// MC_PHYRSTZ is active high on this PHY generation, and set out of reset.
    pub const PHY_RESET: u32 = 1;
    /// MC_CLKDIS: audio, CSC, CEC and HDCP clocks off; pixel and TMDS on.
    pub const CLKDIS_VIDEO_ONLY: u32 = 0x78;
    /// MC_LOCKONCLOCK: a clock was seen since its bit was last cleared (write 1 to clear).
    pub const CLOCK_PIXEL: u32 = 1 << 6;
    pub const CLOCK_TMDS: u32 = 1 << 5;
}

pub const DDC_ADDR: u32 = 0x50;
pub const DDC_SEGMENT_ADDR: u32 = 0x30;
pub const PHY_I2C_ADDR: u32 = 0x69;
/// The DDC master's SCL and SDA pads, GPIO4_C0 and GPIO4_C1, on `GRF_GPIO4C_IOMUX` function
/// [`DDC_IOMUX_FUNC`] (docs/hw-specs/rigol-dho900.md, section 6). GPIO4_C2, the next field of the
/// same register, is the LCD backlight's PWM0: the IOMUX takes hiword-masked writes, one 2-bit
/// field per pin, so routing these two never touches it.
pub const DDC_PINS: [Pin; 2] = [Pin::new(4, 'C', 0), Pin::new(4, 'C', 1)];
pub const DDC_IOMUX_FUNC: u8 = 3;
const MS: u64 = 1_000_000;
/// One 128-byte EDID block's share of a read's deadline, clock stretching included. A read of
/// `n` blocks has `n` shares (time a block leaves unused carries to the next), so a two-block
/// sink reads within one hot-plug poll interval and an eight-block one within four. The read
/// runs on the HDMI worker, off core 0.
const EDID_BLOCK_BUDGET_NS: u64 = crate::multi_head::HPD_POLL_NS / 2;

/// The TMDS PHY's analog settings for one pixel clock (PHY I2C registers).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TmdsPhyConfig {
    pub cpce_ctrl: u16,
    pub gmp_ctrl: u16,
    pub curr_ctrl: u16,
    pub txterm: u16,
    pub cksymtx_ctrl: u16,
    pub vlev_ctrl: u16,
}

/// PLL settings: RK3399 TRM part 2, table 5-6, the 8-bit rows without pixel repetition. The rows
/// fall in four bands; a clock between two bands takes the upper one's.
const fn tmds_phy(cpce_ctrl: u16, curr_ctrl: u16, gmp_ctrl: u16, driver: (u16, u16)) -> TmdsPhyConfig {
    let (txterm, level) = driver;
    TmdsPhyConfig { cpce_ctrl, gmp_ctrl, curr_ctrl, txterm, cksymtx_ctrl: CKSYMTX_NO_PREEMPHASIS, vlev_ctrl: level << 5 | level }
}

/// CKSYMTXCTRL: override (15), data (3) and clock (0) symbols driven, no pre-emphasis (2, 1).
const CKSYMTX_NO_PREEMPHASIS: u16 = 1 << 15 | 1 << 3 | 1;
/// (TXTERM, supply level) for a 0.5 V swing on 50 ohm lines. Up to 165 MHz HDMI wants the high
/// level at 3.3 V, so the source is unterminated (7) and the low level is 2.8 V (level 19).
const DRIVER_OPEN: (u16, u16) = (7, 19);
/// Above 165 MHz: 100 ohm source termination (4), low level 2.675 V (level 10).
const DRIVER_100_OHM: (u16, u16) = (4, 10);

/// The RK3399's TMDS PHY settings by pixel clock. Derivation and sources:
/// `os/docs/hw/dho900/rk3399-soc-io-map.md`, "HDMI transmitter bring-up".
pub static RK3399_TMDS_PHY: [(u64, TmdsPhyConfig); 5] = [
    (44_900_000, tmds_phy(0x00b3, 0x0018, 0, DRIVER_OPEN)),
    (90_000_000, tmds_phy(0x0072, 0x0028, 1, DRIVER_OPEN)),
    (165_000_000, tmds_phy(0x0051, 0x0038, 2, DRIVER_OPEN)),
    (182_750_000, tmds_phy(0x0051, 0x0038, 2, DRIVER_100_OHM)),
    (340_000_000, tmds_phy(0x0040, 0x0038, 3, DRIVER_100_OHM)),
];

/// The slowest TMDS clock; slower modes need pixel repetition, which is not set up here.
pub const TMDS_MIN_PIXEL_HZ: u64 = 25_000_000;

pub mod phy_reg {
    pub const CKCALCTRL: u8 = 0x05;
    pub const CPCE_CTRL: u8 = 0x06;
    pub const CKSYMTXCTRL: u8 = 0x09;
    pub const VLEVCTRL: u8 = 0x0e;
    pub const CURRCTRL: u8 = 0x10;
    pub const PLLPHBYCTRL: u8 = 0x13;
    pub const GMPCTRL: u8 = 0x15;
    pub const TXTERM: u8 = 0x19;
}

/// The board's PHY settings by pixel clock: each entry serves clocks up to its bound.
pub fn tmds_phy_for(table: &[(u64, TmdsPhyConfig)], pixel_hz: u64) -> Option<TmdsPhyConfig> {
    if pixel_hz < TMDS_MIN_PIXEL_HZ { return None; }
    table.iter().filter(|(max, _)| pixel_hz <= *max).min_by_key(|(max, _)| *max).map(|(_, c)| *c)
}

impl TmdsPhyConfig {
    /// PHY I2C writes in order.
    pub fn writes(&self) -> [(u8, u16); 6] {
        use phy_reg::*;
        [(CPCE_CTRL, self.cpce_ctrl), (GMPCTRL, self.gmp_ctrl), (CURRCTRL, self.curr_ctrl), (TXTERM, self.txterm), (CKSYMTXCTRL, self.cksymtx_ctrl), (VLEVCTRL, self.vlev_ctrl)]
    }
}

/// How many PHY registers a [`PhySnapshot`] holds, from register 0.
pub const PHY_SNAPSHOT_REGS: usize = 0x20;

/// The transmitter as it stood, still powered, when the PHY's PLL did not lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhySnapshot {
    pub phy_type: u8,
    pub phy_stat0: u8,
    pub phy_conf0: u8,
    pub phy_tst0: u8,
    pub phyrstz: u8,
    pub clkdis: u8,
    /// MC_LOCKONCLOCK, cleared just before the power-on: the clocks that ran since.
    pub clocks: u8,
    /// PHY registers 0x00.. over its I2C master; `None` where the read failed.
    pub regs: [Option<u16>; PHY_SNAPSHOT_REGS],
}

/// How long the PHY's PLL gets to lock. The i.MX 6 data sheet gives the same PHY family 3.35 ms at
/// its slowest pixel clock.
const PHY_LOCK_NS: u64 = 20 * MS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HdmiError {
    NotConnected,
    DdcNack { offset: u8 },
    DdcTimeout,
    PhyI2cTimeout,
    /// The PHY's I2C master reported an error (no ACK) for this PHY register.
    PhyI2cNack { reg: u8 },
    PhyNoLock(PhySnapshot),
    Edid(EdidError),
}

// --- EDID ---------------------------------------------------------------------------------------------

/// A parsed mode as the VOP, DSI and frame composer take it.
pub const fn timing_from_mode(m: &DisplayMode) -> Timing {
    Timing { pixel_hz: m.pixel_hz, hactive: m.hactive, hfp: m.hfp, hsync: m.hsync, hbp: m.hbp, vactive: m.vactive, vfp: m.vfp, vsync: m.vsync, vbp: m.vbp, hsync_high: m.hsync_high, vsync_high: m.vsync_high }
}

// --- the transmitter ---------------------------------------------------------------------------------

pub struct Hdmi<M: Mmio> {
    pub m: M,
    hpd_level: bool,
}

impl<M: Mmio> Hdmi<M> {
    pub fn new(m: M) -> Self {
        Self { m, hpd_level: true }
    }

    pub fn rd(&self, r: u32) -> u8 {
        self.m.r32(r * 4) as u8
    }

    pub fn wr(&self, r: u32, v: u32) {
        self.m.w32(r * 4, v & 0xff)
    }

    /// (design, revision, product 0, product 1); a TX core reads product 0xa0 / 0x01.
    pub fn id(&self) -> [u8; 4] {
        [self.rd(reg::DESIGN_ID), self.rd(reg::REVISION_ID), self.rd(reg::PRODUCT_ID0), self.rd(reg::PRODUCT_ID1)]
    }

    pub fn connected(&self) -> bool {
        u32::from(self.rd(reg::PHY_STAT0)) & bits::PHY_HPD != 0
    }

    /// The PHY idle with its HPD comparator on, all interrupt sources muted except the PHY's
    /// HPD change.
    pub fn init_irqs(&mut self) {
        self.phy_idle();
        for r in reg::IH_MUTE_FIRST..=reg::IH_MUTE_LAST {
            self.wr(r, 0xff);
        }
        self.wr(reg::PHY_MASK0, !bits::PHY_HPD);
        self.hpd_level = true;
        self.wr(reg::PHY_POL0, bits::PHY_HPD);
        self.wr(reg::IH_PHY_STAT0, bits::IH_PHY_HPD);
        self.wr(reg::IH_MUTE_PHY_STAT0, !bits::IH_PHY_HPD);
        self.wr(reg::IH_MUTE, 0);
    }

    /// Mutes every interrupt of the transmitter, or lets a waiting one raise its line again.
    pub fn mute_irqs(&self, muted: bool) {
        self.wr(reg::IH_MUTE, if muted { bits::IH_MUTE_ALL } else { 0 });
    }

    /// A hot-plug change waits for [`Self::take_hotplug`].
    pub fn hotplug_pending(&self) -> bool {
        u32::from(self.rd(reg::IH_PHY_STAT0)) & bits::IH_PHY_HPD != 0
    }

    /// Takes a pending hot-plug change; returns the new state. The polarity flips so the next
    /// edge raises the interrupt again.
    pub fn take_hotplug(&mut self) -> Option<bool> {
        if !self.hotplug_pending() {
            return None;
        }
        let now = self.connected();
        self.hpd_level = !now;
        self.wr(reg::PHY_POL0, if self.hpd_level { bits::PHY_HPD } else { 0 });
        self.wr(reg::IH_PHY_STAT0, bits::IH_PHY_HPD);
        Some(now)
    }

    /// Starts one DDC master operation and waits for its end; NACK or timeout as errors.
    fn i2cm_op(&self, clock: &impl Clock, op: u32, offset: u8, budget: u64) -> Result<(), HdmiError> {
        let timeout = budget.min(10 * MS);
        if timeout == 0 { return Err(HdmiError::DdcTimeout); }
        self.wr(reg::I2CM_OPERATION, op);
        const STEP: u64 = 20_000;
        let st = makepad_os_core::safe_hw::poll_bounded(|| clock.now_ns(), timeout, timeout.div_ceil(STEP) as u32, || {
            let st = u32::from(self.rd(reg::IH_I2CM_STAT0));
            Ok((st & (bits::I2CM_DONE | bits::I2CM_ERROR) != 0).then_some(st))
        }, || clock.wait(STEP)).map_err(|_| HdmiError::DdcTimeout)?;
        self.wr(reg::IH_I2CM_STAT0, bits::I2CM_DONE | bits::I2CM_ERROR);
        if st & bits::I2CM_ERROR != 0 {
            return Err(HdmiError::DdcNack { offset });
        }
        Ok(())
    }

    /// The DDC master reset to standard mode, addressing `slave`.
    fn i2cm_setup(&self, slave: u8) {
        self.wr(reg::I2CM_SOFTRSTZ, 0);
        self.wr(reg::I2CM_DIV, 0);
        self.wr(reg::I2CM_SLAVE, u32::from(slave));
        self.wr(reg::I2CM_SEGADDR, DDC_SEGMENT_ADDR);
    }

    /// One segment, sharing the enclosing EDID deadline. Read the tail bytewise to avoid
    /// reading registers beyond a caller's requested range.
    fn i2cm_read(&self, clock: &impl Clock, segment: u8, offset: u8, mut out: &mut [u8], start: u64, budget: u64) -> Result<(), HdmiError> {
        if segment != 0 {
            self.wr(reg::I2CM_SEGPTR, u32::from(segment));
        }
        let mut at = offset;
        while !out.is_empty() {
            let (n, op, data) = match (out.len() >= 8, segment != 0) {
                (true, false) => (8, bits::I2CM_OP_READ8, reg::I2CM_READ_BUFF0),
                (true, true) => (8, bits::I2CM_OP_READ8_EXT, reg::I2CM_READ_BUFF0),
                (false, false) => (1, bits::I2CM_OP_READ, reg::I2CM_DATAI),
                (false, true) => (1, bits::I2CM_OP_READ_EXT, reg::I2CM_DATAI),
            };
            let left = budget.saturating_sub(clock.now_ns().wrapping_sub(start));
            self.wr(reg::I2CM_ADDRESS, u32::from(at));
            self.i2cm_op(clock, op, at, left)?;
            let (chunk, tail) = out.split_at_mut(n);
            for (i, byte) in chunk.iter_mut().enumerate() {
                *byte = self.rd(data + i as u32);
            }
            at = at.wrapping_add(n as u8);
            out = tail;
        }
        Ok(())
    }

    /// One 128-byte EDID block over DDC (standard mode).
    pub fn read_edid_block(&self, clock: &impl Clock, block: u8) -> Result<[u8; 128], HdmiError> {
        self.edid_block(clock, block, clock.now_ns(), EDID_BLOCK_BUDGET_NS)
    }

    fn edid_block(&self, clock: &impl Clock, block: u8, start: u64, budget: u64) -> Result<[u8; 128], HdmiError> {
        self.i2cm_setup(DDC_ADDR as u8);
        let mut b = [0u8; 128];
        self.i2cm_read(clock, block / 2, (block & 1) * 128, &mut b, start, budget)?;
        Ok(b)
    }

    /// The sink's EDID, parsed: the base block and every extension, up to [`MAX_EDID_BLOCKS`].
    /// An HDMI Forum sink may announce only its first extension in the base block and give the
    /// real count in that block's HF-EEODB, so the count is taken again once block 1 is in.
    pub fn read_edid(&self, clock: &impl Clock) -> Result<ParsedEdid, HdmiError> {
        if !self.connected() {
            return Err(HdmiError::NotConnected);
        }
        let mut blocks = [[0u8; 128]; MAX_EDID_BLOCKS];
        let start = clock.now_ns();
        blocks[0] = self.edid_block(clock, 0, start, EDID_BLOCK_BUDGET_NS)?;
        let mut n = edid_total_blocks(&blocks[0], None);
        if n > 1 {
            blocks[1] = self.edid_block(clock, 1, start, 2 * EDID_BLOCK_BUDGET_NS)?;
            n = edid_total_blocks(&blocks[0], Some(&blocks[1]));
        }
        for b in 2..n {
            blocks[b] = self.edid_block(clock, b as u8, start, (b as u64 + 1) * EDID_BLOCK_BUDGET_NS)?;
        }
        parse_edid_blocks(&blocks[..n]).map_err(HdmiError::Edid)
    }

    /// The DDC master as a `DdcBus` (see the module comment for what it can carry).
    pub fn ddc<'a, C: Clock>(&'a self, clock: &'a C) -> HdmiDdc<'a, M, C> {
        HdmiDdc { hdmi: self, clock, segment: 0 }
    }

    /// Frame composer input timing (DVI mode, DE active high).
    pub fn set_frame_composer(&self, t: &Timing) {
        let conf = (t.vsync_high as u32) << 6 | (t.hsync_high as u32) << 5 | 1 << 4;
        self.wr(reg::FC_INVIDCONF, conf);
        let hblank = t.htotal() - t.hactive;
        let vblank = t.vtotal() - t.vactive;
        self.wr(reg::FC_INHACTV0, t.hactive);
        self.wr(reg::FC_INHACTV1, t.hactive >> 8);
        self.wr(reg::FC_INHBLANK0, hblank);
        self.wr(reg::FC_INHBLANK1, hblank >> 8);
        self.wr(reg::FC_INVACTV0, t.vactive);
        self.wr(reg::FC_INVACTV1, t.vactive >> 8);
        self.wr(reg::FC_INVBLANK, vblank);
        self.wr(reg::FC_HSYNCINDELAY0, t.hfp);
        self.wr(reg::FC_HSYNCINDELAY1, t.hfp >> 8);
        self.wr(reg::FC_HSYNCINWIDTH0, t.hsync);
        self.wr(reg::FC_HSYNCINWIDTH1, t.hsync >> 8);
        self.wr(reg::FC_VSYNCINDELAY, t.vfp);
        self.wr(reg::FC_VSYNCINWIDTH, t.vsync);
        // Control period: minimum 12 pixels, extended 32, spacing 1; channel preambles.
        self.wr(reg::FC_CTRLDUR, 12);
        self.wr(reg::FC_EXCTRLDUR, 32);
        self.wr(reg::FC_EXCTRLSPAC, 1);
        self.wr(reg::FC_CH0PREAM, 0x0b);
        self.wr(reg::FC_CH1PREAM, 0x16);
        self.wr(reg::FC_CH2PREAM, 0x21);
    }

    /// One PHY I2C master operation on PHY register `r` (slave [`PHY_I2C_ADDR`]): started,
    /// waited for (done or error, at most 2 ms) and its status cleared.
    fn phy_i2cm_op(&self, clock: &impl Clock, r: u8, op: u32) -> Result<(), HdmiError> {
        self.wr(reg::PHY_I2CM_OPERATION, op);
        let mut st = 0;
        if !poll(clock, 2 * MS, 10_000, || {
            st = u32::from(self.rd(reg::IH_I2CMPHY_STAT0));
            st & (bits::I2CM_DONE | bits::I2CM_ERROR) != 0
        }) {
            return Err(HdmiError::PhyI2cTimeout);
        }
        self.wr(reg::IH_I2CMPHY_STAT0, bits::I2CM_DONE | bits::I2CM_ERROR);
        if st & bits::I2CM_ERROR != 0 {
            return Err(HdmiError::PhyI2cNack { reg: r });
        }
        Ok(())
    }

    fn phy_i2c_write(&self, clock: &impl Clock, r: u8, v: u16) -> Result<(), HdmiError> {
        self.wr(reg::IH_I2CMPHY_STAT0, 0xff);
        self.wr(reg::PHY_I2CM_SLAVE, PHY_I2C_ADDR);
        self.wr(reg::PHY_I2CM_ADDRESS, u32::from(r));
        self.wr(reg::PHY_I2CM_DATAO_1, u32::from(v >> 8));
        self.wr(reg::PHY_I2CM_DATAO_0, u32::from(v & 0xff));
        self.phy_i2cm_op(clock, r, bits::PHY_I2CM_OP_WRITE)
    }

    /// Reads TMDS PHY register `r` back over the PHY's I2C master: the 16-bit value, high byte
    /// from `PHY_I2CM_DATAI_1`, low byte from `PHY_I2CM_DATAI_0`.
    pub fn phy_i2c_read(&self, clock: &impl Clock, r: u8) -> Result<u16, HdmiError> {
        self.wr(reg::IH_I2CMPHY_STAT0, 0xff);
        self.wr(reg::PHY_I2CM_SLAVE, PHY_I2C_ADDR);
        self.wr(reg::PHY_I2CM_ADDRESS, u32::from(r));
        self.phy_i2cm_op(clock, r, bits::PHY_I2CM_OP_READ)?;
        Ok(u16::from(self.rd(reg::PHY_I2CM_DATAI_1)) << 8 | u16::from(self.rd(reg::PHY_I2CM_DATAI_0)))
    }

    /// TMDS transmitter off, PHY out of reset with its HPD comparator on: a plugged sink is
    /// seen. `set_mode` powers the transmitter up again.
    pub fn phy_idle(&self) {
        self.wr(reg::MC_PHYRSTZ, 0);
        self.wr(reg::PHY_CONF0, bits::CONF0_IDLE);
    }

    fn phy_snapshot(&self, clock: &impl Clock) -> PhySnapshot {
        PhySnapshot {
            phy_type: self.rd(reg::CONFIG2_ID),
            phy_stat0: self.rd(reg::PHY_STAT0),
            phy_conf0: self.rd(reg::PHY_CONF0),
            phy_tst0: self.rd(reg::PHY_TST0),
            phyrstz: self.rd(reg::MC_PHYRSTZ),
            clkdis: self.rd(reg::MC_CLKDIS),
            clocks: self.rd(reg::MC_LOCKONCLOCK),
            regs: core::array::from_fn(|r| self.phy_i2c_read(clock, r as u8).ok()),
        }
    }

    /// Video path for `t` (RGB 4:4:4 8-bit, no colour conversion) and the TMDS PHY, in the order
    /// of TRM part 2, 5.6.5. The PHY's PLL locks to the pixel clock, so the VOP must be running.
    pub fn set_mode(&self, clock: &impl Clock, t: &Timing, phy: &TmdsPhyConfig) -> Result<(), HdmiError> {
        self.wr(reg::MC_PHYRSTZ, bits::PHY_RESET);
        self.wr(reg::PHY_CONF0, bits::CONF0_IDLE | bits::CONF0_PDDQ);
        self.set_frame_composer(t);
        // Video packetizer in bypass, 24 bit, no pixel repetition.
        self.wr(reg::VP_PR_CD, 0x40);
        self.wr(reg::VP_STUFF, 0);
        self.wr(reg::VP_REMAP, 0);
        self.wr(reg::VP_CONF, 0x46);
        // Video sampler: RGB 4:4:4 8 bit; blanking data stuffed.
        self.wr(reg::TX_INVID0, 0x01);
        self.wr(reg::TX_INSTUFFING, 0x07);
        self.wr(reg::MC_FLOWCTRL, 0);

        // Out of retention first, so the PHY resets in normal operation. Its registers answer only
        // out of reset and power-down.
        self.wr(reg::MC_HEACPHY_RST, 1);
        let ready = bits::CONF0_IDLE | bits::CONF0_SVSRET;
        self.wr(reg::PHY_CONF0, ready | bits::CONF0_PDDQ);
        clock.wait(MS);
        self.wr(reg::MC_PHYRSTZ, 0);
        self.wr(reg::PHY_CONF0, ready);
        clock.wait(MS);
        for (r, v) in phy.writes() {
            self.phy_i2c_write(clock, r, v)?;
        }
        self.wr(reg::MC_LOCKONCLOCK, 0xff);
        self.wr(reg::PHY_CONF0, ready | bits::CONF0_TXPWRON);
        if !poll(clock, PHY_LOCK_NS, 100_000, || u32::from(self.rd(reg::PHY_STAT0)) & bits::PHY_TX_LOCK != 0) {
            return Err(HdmiError::PhyNoLock(self.phy_snapshot(clock)));
        }
        self.wr(reg::MC_CLKDIS, bits::CLKDIS_VIDEO_ONLY);
        // Soft-reset the TMDS clock domain so the new timing starts clean.
        self.wr(reg::MC_SWRSTZ, !0x02);
        // The frame composer takes its timing over with a write after the TMDS clock is on.
        self.wr(reg::FC_VSYNCINWIDTH, t.vsync);
        Ok(())
    }
}

/// The DW-HDMI DDC master as a [`DdcBus`]: register-style reads (EDID, E-DDC through the
/// hardware segment pointer) and two-byte writes; nothing longer and no plain read.
pub struct HdmiDdc<'a, M: Mmio, C: Clock> {
    hdmi: &'a Hdmi<M>,
    clock: &'a C,
    segment: u8,
}

fn ddc_err(e: HdmiError) -> DdcError {
    match e {
        HdmiError::DdcNack { .. } => DdcError::Nack,
        HdmiError::DdcTimeout => DdcError::Timeout,
        _ => DdcError::BusIo,
    }
}

impl<M: Mmio, C: Clock> DdcBus for HdmiDdc<'_, M, C> {
    fn i2c_write(&mut self, addr_7bit: u8, data: &[u8]) -> Result<(), DdcError> {
        if addr_7bit == DDC_SEGMENT_ADDR as u8 && data.len() == 1 {
            self.segment = data[0];
            return Ok(());
        }
        let [reg_addr, value] = data else { return Err(DdcError::BusIo) };
        let h = self.hdmi;
        h.i2cm_setup(addr_7bit);
        h.wr(reg::I2CM_ADDRESS, u32::from(*reg_addr));
        h.wr(reg::I2CM_DATAO, u32::from(*value));
        h.i2cm_op(self.clock, bits::I2CM_OP_WRITE, *reg_addr, 10 * MS).map_err(ddc_err)
    }

    fn i2c_read(&mut self, _addr_7bit: u8, _out: &mut [u8]) -> Result<(), DdcError> {
        Err(DdcError::BusIo)
    }

    fn i2c_write_read(&mut self, addr_7bit: u8, write: &[u8], read: &mut [u8]) -> Result<(), DdcError> {
        let [offset] = write else { return Err(DdcError::BusIo) };
        let segment = core::mem::take(&mut self.segment);
        if usize::from(*offset) + read.len() > 256 {
            return Err(DdcError::BusIo); // a read never crosses into the next segment
        }
        self.hdmi.i2cm_setup(addr_7bit);
        let start = self.clock.now_ns();
        let budget = EDID_BLOCK_BUDGET_NS * read.len().div_ceil(128) as u64;
        self.hdmi.i2cm_read(self.clock, segment, *offset, read, start, budget).map_err(ddc_err)
    }

    fn delay_ms(&mut self, ms: u32) {
        self.clock.wait(u64::from(ms) * MS);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::mmio::sim::{FakeClock, RegSim};
    use alloc::rc::Rc;
    use alloc::vec::Vec;
    use core::cell::RefCell;
    use makepad_os_core::ddc_ci::{ddcci_get_vcp, read_edid_over_ddc, VCP_BRIGHTNESS};

    /// An EDID base block with a 1080p60 preferred timing, manufacturer "MKP", product 0x1234.
    pub(crate) fn edid_1080p() -> [u8; 128] {
        let mut b = [0u8; 128];
        b[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        let id: u16 = (13 << 10) | (11 << 5) | 16; // M K P
        b[8..10].copy_from_slice(&id.to_be_bytes());
        b[10..12].copy_from_slice(&0x1234u16.to_le_bytes());
        (b[18], b[19]) = (1, 3);
        let dtd = [0x02, 0x3a, 0x80, 0x18, 0x71, 0x38, 0x2d, 0x40, 0x58, 0x2c, 0x45, 0x00, 0, 0, 0, 0, 0, 0x1e];
        b[0x36..0x36 + 18].copy_from_slice(&dtd);
        let sum = b.iter().fold(0u8, |s, &x| s.wrapping_add(x));
        b[127] = 0u8.wrapping_sub(sum);
        b
    }

    /// A CTA-861 extension block holding `data` (data block headers included) and no DTD.
    pub(crate) fn cta_block(data: &[u8]) -> [u8; 128] {
        let mut b = [0u8; 128];
        (b[0], b[1], b[2]) = (0x02, 3, 4 + data.len() as u8);
        b[4..4 + data.len()].copy_from_slice(data);
        seal(&mut b);
        b
    }

    pub(crate) fn seal(b: &mut [u8; 128]) {
        let sum = b[..127].iter().fold(0u8, |s, &x| s.wrapping_add(x));
        b[127] = 0u8.wrapping_sub(sum);
    }

    /// A DW-HDMI register model with a one-block EDID ROM (see [`sim_rom`]).
    pub(crate) fn sim(edid: [u8; 128], connected: bool) -> (RegSim, Rc<RefCell<Vec<(u8, u16)>>>) {
        sim_rom(alloc::vec![edid], connected)
    }

    /// A DW-HDMI register model: DDC reads from an EDID ROM of `rom.len()` blocks, two to an
    /// E-DDC segment (a read past its end NACKs), DDC writes complete, PHY I2C completes at
    /// once (a read returns the register's last written value), the PHY locks when powered, out of
    /// retention and out of reset.
    pub(crate) fn sim_rom(rom: Vec<[u8; 128]>, connected: bool) -> (RegSim, Rc<RefCell<Vec<(u8, u16)>>>) {
        let s = RegSim::new();
        let phy_log = Rc::new(RefCell::new(Vec::new()));
        let log = phy_log.clone();
        s.set(reg::PHY_STAT0 * 4, if connected { bits::PHY_HPD } else { 0 });
        s.on_write(move |r, off, v| {
            match off / 4 {
                reg::I2CM_OPERATION if v == bits::I2CM_OP_WRITE => r.set(reg::IH_I2CM_STAT0 * 4, bits::I2CM_DONE),
                reg::I2CM_OPERATION => {
                    let segment = match v {
                        bits::I2CM_OP_READ | bits::I2CM_OP_READ8 => Some(0),
                        bits::I2CM_OP_READ_EXT | bits::I2CM_OP_READ8_EXT => Some(r.get(reg::I2CM_SEGPTR * 4) as usize),
                        _ => None,
                    };
                    let at = segment.map(|seg| seg * 256 + r.get(reg::I2CM_ADDRESS * 4) as usize);
                    let (data, n) = if matches!(v, bits::I2CM_OP_READ8 | bits::I2CM_OP_READ8_EXT) {
                        (reg::I2CM_READ_BUFF0, 8)
                    } else {
                        (reg::I2CM_DATAI, 1)
                    };
                    let mut status = bits::I2CM_DONE;
                    for i in 0..n {
                        let byte = at.filter(|_| r.get(reg::I2CM_SLAVE * 4) == DDC_ADDR)
                            .and_then(|at| rom.get((at + i) / 128).map(|b| b[(at + i) % 128]));
                        if byte.is_none() { status = bits::I2CM_ERROR; }
                        r.set((data + i as u32) * 4, u32::from(byte.unwrap_or(0)));
                    }
                    r.set(reg::IH_I2CM_STAT0 * 4, status);
                }
                reg::IH_I2CM_STAT0 | reg::IH_I2CMPHY_STAT0 | reg::IH_PHY_STAT0 | reg::MC_LOCKONCLOCK => {
                    r.set(off, r.get(off) & !v);
                    return true;
                }
                reg::PHY_I2CM_OPERATION if v == bits::PHY_I2CM_OP_READ => {
                    let reg_ = r.get(reg::PHY_I2CM_ADDRESS * 4) as u8;
                    let val = log.borrow().iter().rev().find(|(a, _)| *a == reg_).map_or(0, |&(_, v)| u32::from(v));
                    r.set(reg::PHY_I2CM_DATAI_1 * 4, val >> 8);
                    r.set(reg::PHY_I2CM_DATAI_0 * 4, val & 0xff);
                    r.set(reg::IH_I2CMPHY_STAT0 * 4, bits::I2CM_DONE);
                }
                reg::PHY_I2CM_OPERATION => {
                    let reg_ = r.get(reg::PHY_I2CM_ADDRESS * 4) as u8;
                    let val = (r.get(reg::PHY_I2CM_DATAO_1 * 4) << 8 | r.get(reg::PHY_I2CM_DATAO_0 * 4)) as u16;
                    log.borrow_mut().push((reg_, val));
                    r.set(reg::IH_I2CMPHY_STAT0 * 4, bits::I2CM_DONE);
                }
                reg::PHY_CONF0 => {
                    let on = bits::CONF0_TXPWRON | bits::CONF0_SVSRET;
                    let lock = v & (on | bits::CONF0_PDDQ) == on && r.get(reg::MC_PHYRSTZ * 4) == 0;
                    let s0 = r.get(reg::PHY_STAT0 * 4) & !bits::PHY_TX_LOCK;
                    r.set(reg::PHY_STAT0 * 4, s0 | lock as u32);
                }
                _ => {}
            }
            false
        });
        (s, phy_log)
    }

    #[test]
    fn edid_through_core_and_register_style_ddc_bus() {
        let e = parse_edid_blocks(&[edid_1080p()]).unwrap();
        assert_eq!((&e.manufacturer, e.product_code, e.version), (b"MKP", 0x1234, (1, 3)));
        assert_eq!(timing_from_mode(&e.preferred_mode), Timing::CEA_1080P60, "the CEA 1080p60 descriptor");
        let mut bad = edid_1080p();
        bad[20] ^= 1;
        assert_eq!(parse_edid_blocks(&[bad]), Err(EdidError::BadChecksum { block: 0 }));

        let (s, _) = sim(edid_1080p(), true);
        let h = Hdmi::new(s.clone());
        let clock = FakeClock::default();
        let mut ddc = h.ddc(&clock);
        let mut out = [[0u8; 128]; MAX_EDID_BLOCKS];
        assert_eq!(read_edid_over_ddc(&mut ddc, &mut out), Ok(1), "E-DDC through the DdcBus");
        assert_eq!(out[0], edid_1080p());
        // A two-byte write is one transaction: slave, register address, data.
        s.clear_log();
        assert_eq!(ddc.i2c_write(0x3a, &[0x05, 0x7f]), Ok(()));
        let w = s.writes();
        for (r, v) in [(reg::I2CM_SLAVE, 0x3a), (reg::I2CM_ADDRESS, 0x05), (reg::I2CM_DATAO, 0x7f), (reg::I2CM_OPERATION, bits::I2CM_OP_WRITE)] {
            assert!(w.contains(&(r * 4, v)), "register {r:#x} = {v:#x}");
        }
        // DDC/CI does not fit the master: refused before anything reaches the wire.
        s.clear_log();
        assert_eq!(ddcci_get_vcp(&mut ddc, VCP_BRIGHTNESS), Err(DdcError::BusIo));
        assert_eq!((ddc.i2c_read(0x37, &mut [0; 11]), s.writes().len()), (Err(DdcError::BusIo), 0));
        assert_eq!(ddc.i2c_write_read(0x50, &[0x80], &mut [0; 129]), Err(DdcError::BusIo), "no read across a segment");
    }

    #[test]
    fn edid_slow_progress_does_not_restart_the_budget() {
        let (s, _) = sim(edid_1080p(), true);
        let clock = Rc::new(FakeClock::default());
        let tick = clock.clone();
        s.on_read(move |_, off| {
            if off == reg::IH_I2CM_STAT0 * 4 { tick.wait(EDID_BLOCK_BUDGET_NS / 10); }
            None
        });
        let h = Hdmi::new(s.clone());
        assert_eq!(h.read_edid(&*clock).unwrap_err(), HdmiError::DdcTimeout);
        assert_eq!(clock.now_ns(), EDID_BLOCK_BUDGET_NS, "a single deadline spans all bursts");
        assert_eq!(s.get(reg::I2CM_ADDRESS * 4), 80);
    }

    /// Each EDID operation reads eight bytes on the wire.
    fn ddc_takes(s: &RegSim, clock: &Rc<FakeClock>, per_byte: u64) {
        let tick = clock.clone();
        s.on_read(move |_, off| {
            if off == reg::IH_I2CM_STAT0 * 4 { tick.wait(8 * per_byte); }
            None
        });
    }

    #[test]
    fn edid_reads_every_extension_an_hf_eeodb_announces() {
        use makepad_os_core::edid::edid_fingerprint;
        // The base block announces one extension; block 1's HF-EEODB says there are two, and
        // the second (block 2) sits behind E-DDC segment 1.
        let mut base = edid_1080p();
        base[126] = 1;
        seal(&mut base);
        let first = cta_block(&[0xe2, 0x78, 2, 0x41, 0x80 | 16]);
        let second = cta_block(&[0x43, 4, 63, 97]);
        let (s, _) = sim_rom(alloc::vec![base, first, second], true);
        let clock = Rc::new(FakeClock::default());
        ddc_takes(&s, &clock, 400_000);
        let e = Hdmi::new(s.clone()).read_edid(&*clock).unwrap();
        let ops: Vec<_> = s.writes().into_iter().filter_map(|(off, op)| (off == reg::I2CM_OPERATION * 4).then_some(op)).collect();
        assert_eq!(&ops[..32], &[1 << 2; 32]);
        assert_eq!(&ops[32..], &[1 << 3; 16]);
        let vics: Vec<u8> = e.modes().iter().map(|m| m.vic).collect();
        for vic in [4, 63, 97] {
            assert!(vics.contains(&vic), "VIC {vic} from block 2: {vics:?}");
        }
        assert_eq!(e.edid_fingerprint, edid_fingerprint([base, first, second].as_flattened()), "all three blocks hashed");
        assert!(s.writes().contains(&(reg::I2CM_SEGPTR * 4, 1)), "block 2 through segment pointer 1");
        assert_eq!(clock.now_ns(), 3 * 128 * 400_000, "three blocks at 0.4 ms a byte, inside their 375 ms");

        // Eight blocks (the most an EDID has here): 410 ms on the same bus, past one poll
        // interval but inside the read's four.
        let mut blocks = alloc::vec![base, cta_block(&[0xe2, 0x78, 7, 0x41, 16])];
        blocks.extend((0..6).map(|i| cta_block(&[0x41, [2, 4, 17, 19, 31, 32][i]])));
        let (s, _) = sim_rom(blocks.clone(), true);
        let clock = Rc::new(FakeClock::default());
        ddc_takes(&s, &clock, 400_000);
        let e = Hdmi::new(s).read_edid(&*clock).unwrap();
        assert_eq!(e.edid_fingerprint, edid_fingerprint(blocks.as_flattened()));
        assert!(e.modes().iter().any(|m| m.vic == 32), "the last block's 1080p24");
        assert!(clock.now_ns() > crate::multi_head::HPD_POLL_NS && clock.now_ns() < 8 * EDID_BLOCK_BUDGET_NS);

        // An extension the sink announces but does not answer for fails the read.
        let (s, _) = sim_rom(alloc::vec![base, first], true);
        assert_eq!(Hdmi::new(s).read_edid(&FakeClock::default()), Err(HdmiError::DdcNack { offset: 0 }), "block 2 missing");
    }

    #[test]
    fn ddc_pins_route_beside_the_backlight_pwm_without_touching_it() {
        use crate::mmio::{apply_hiword, hiword};
        // GRF_GPIO4C_IOMUX holds GPIO4_C0..C7, two bits each, written hiword-masked per field;
        // GPIO4_C2 (PWM0, the LCD backlight) is on function 1.
        let backlight = Pin::new(4, 'C', 2);
        let field = |p: Pin| u32::from(p.idx % 8) * 2;
        let mut iomux = 1 << field(backlight);
        for p in DDC_PINS {
            assert_eq!((p.bank, p.idx / 8), (backlight.bank, backlight.idx / 8), "the backlight's IOMUX register");
            iomux = apply_hiword(iomux, hiword(0b11 << field(p), u32::from(DDC_IOMUX_FUNC) << field(p)));
        }
        assert_eq!(iomux, 0b01_11_11, "C0 and C1 on the DDC master, C2 still PWM0");
        assert_eq!(DDC_PINS.map(|p| p.idx), [16, 17]);
    }

    #[test]
    fn edid_over_ddc_and_hotplug() {
        let (s, _) = sim(edid_1080p(), true);
        let mut h = Hdmi::new(s.clone());
        s.set(reg::MC_PHYRSTZ * 4, bits::PHY_RESET);
        s.set(reg::PHY_CONF0 * 4, bits::CONF0_PDDQ);
        h.init_irqs();
        assert_eq!((s.get(reg::PHY_CONF0 * 4), s.get(reg::MC_PHYRSTZ * 4)), (0x06, 0), "HPD comparator on, PHY out of reset, before any sink is seen");
        assert_eq!(s.get(reg::IH_MUTE * 4), 0, "global interrupt unmuted");
        assert_eq!(s.get(reg::IH_MUTE_PHY_STAT0 * 4), 0xfe, "only HPD unmuted");
        let clock = FakeClock::default();
        let info = h.read_edid(&clock).unwrap();
        assert_eq!((timing_from_mode(&info.preferred_mode), info.mode_count), (Timing::CEA_1080P60, 1));
        assert_eq!(s.get(reg::I2CM_SLAVE * 4), 0x50);

        assert_eq!(h.take_hotplug(), None);
        s.set(reg::IH_PHY_STAT0 * 4, 1);
        s.set(reg::PHY_STAT0 * 4, 0);
        assert_eq!(h.take_hotplug(), Some(false), "unplugged");
        assert_eq!((s.get(reg::PHY_POL0 * 4), s.get(reg::IH_PHY_STAT0 * 4)), (bits::PHY_HPD, 0), "waits for HPD high next, cleared");
        assert_eq!(h.read_edid(&clock).unwrap_err(), HdmiError::NotConnected);
        s.set(reg::IH_PHY_STAT0 * 4, 1);
        s.set(reg::PHY_STAT0 * 4, bits::PHY_HPD);
        assert_eq!(h.take_hotplug(), Some(true), "plugged");
        assert_eq!(s.get(reg::PHY_POL0 * 4), 0);
        assert_eq!(h.read_edid_block(&clock, 1).unwrap_err(), HdmiError::DdcNack { offset: 128 }, "no extension block on this sink");
    }

    #[test]
    fn mode_set_programs_fc_phy_and_waits_for_lock() {
        let (s, phy_log) = sim(edid_1080p(), true);
        let h = Hdmi::new(s.clone());
        let clock = FakeClock::default();
        let phy = TmdsPhyConfig { cpce_ctrl: 0x1, gmp_ctrl: 0x2, curr_ctrl: 0x3, txterm: 0x4, cksymtx_ctrl: 0x5, vlev_ctrl: 0x6 };
        h.set_mode(&clock, &Timing::CEA_1080P60, &phy).unwrap();
        let g = |r: u32| s.get(r * 4);
        assert_eq!(g(reg::FC_INVIDCONF), 0x70, "+hsync +vsync, DE high, DVI, progressive");
        assert_eq!([g(reg::FC_INHACTV0), g(reg::FC_INHACTV1), g(reg::FC_INHBLANK0), g(reg::FC_INHBLANK1)], [0x80, 0x07, 0x18, 0x01], "1920 / 280");
        assert_eq!([g(reg::FC_INVACTV0), g(reg::FC_INVACTV1), g(reg::FC_INVBLANK)], [0x38, 0x04, 45]);
        assert_eq!([g(reg::FC_HSYNCINDELAY0), g(reg::FC_HSYNCINWIDTH0), g(reg::FC_VSYNCINDELAY), g(reg::FC_VSYNCINWIDTH)], [88, 44, 4, 5]);
        assert_eq!(*phy_log.borrow(), phy.writes().to_vec(), "PHY configured over its I2C master");
        assert_eq!(g(reg::MC_CLKDIS), 0x78);
        assert_eq!((g(reg::PHY_CONF0), g(reg::MC_PHYRSTZ)), (0x2e, 0), "powered: out of retention, TXPWRON, HPD sense, data-enable polarity");
        let w = s.writes();
        let conf: Vec<u32> = w.iter().filter(|(r, _)| *r == reg::PHY_CONF0 * 4).map(|&(_, v)| v).collect();
        assert!(conf.iter().all(|v| v & bits::CONF0_ENHPDRXSENSE != 0), "the HPD comparator stays on: {conf:x?}");
        let at = |r: u32, v: u32| w.iter().rposition(|&x| x == (r * 4, v)).unwrap();
        let first_i2c = w.iter().position(|(r, _)| *r == reg::PHY_I2CM_OPERATION * 4).unwrap();
        assert!(at(reg::MC_PHYRSTZ, 1) < at(reg::MC_PHYRSTZ, 0) && at(reg::MC_PHYRSTZ, 0) < first_i2c, "reset, then released before the PHY's registers");
        assert_eq!(conf, [0x16, 0x36, 0x26, 0x2e], "powered down, out of retention, out of power-down, transmitter on");
        assert!(at(reg::PHY_CONF0, 0x36) < at(reg::MC_PHYRSTZ, 0) && at(reg::PHY_CONF0, 0x26) < first_i2c, "out of retention before reset ends, out of power-down before the PHY's registers");
        assert!(at(reg::MC_CLKDIS, 0x78) < at(reg::FC_VSYNCINWIDTH, 5), "a frame composer write after the TMDS clock is on");

        // A PHY that never locks: the error holds the powered state, before anything resets it.
        let s2 = phy_master(bits::I2CM_DONE);
        s2.set(reg::CONFIG2_ID * 4, 0xf3);
        s2.set(reg::PHY_STAT0 * 4, 0xf2);
        s2.set(reg::PHY_I2CM_DATAI_0 * 4, 0x51);
        let Err(HdmiError::PhyNoLock(snap)) = Hdmi::new(s2).set_mode(&clock, &Timing::CEA_1080P60, &phy) else { panic!("locked") };
        assert_eq!((snap.phy_type, snap.phy_stat0, snap.phy_conf0, snap.phyrstz), (0xf3, 0xf2, 0x2e, 0));
        assert_eq!(snap.regs, [Some(0x51); PHY_SNAPSHOT_REGS]);
        // A PHY I2C master that never reports done.
        assert_eq!(Hdmi::new(phy_master(0)).set_mode(&clock, &Timing::CEA_1080P60, &phy), Err(HdmiError::PhyI2cTimeout));
        h.phy_idle();
        assert_eq!(g(reg::PHY_CONF0), 0x06, "transmitter off, HPD comparator on");
    }

    #[test]
    fn tmds_phy_table_follows_the_documented_bands() {
        let at = |khz: u64| tmds_phy_for(&RK3399_TMDS_PHY, khz * 1000).map(|c| (c.cpce_ctrl, c.curr_ctrl, c.gmp_ctrl));
        // TRM table 5-6: the first and last 8-bit row of each band.
        for (rows, want) in [([25_175, 44_900], (0xb3, 0x18, 0)), ([49_500, 90_000], (0x72, 0x28, 1)), ([94_500, 182_750], (0x51, 0x38, 2)), ([185_625, 340_000], (0x40, 0x38, 3))] {
            assert_eq!(rows.map(at), [Some(want); 2], "{rows:?} kHz");
        }
        assert_eq!((at(13_500), at(594_000)), (None, None), "below the TMDS minimum, past HDMI 1.4");
        // The driver changes at 165 MHz. The low level is 3.3 V less the swing and its drop in
        // the source termination, 50 / (1 - n / 8) ohm.
        for (hz, term, millivolts, level) in [(148_500_000, 7, 2800, 19), (185_625_000, 4, 2675, 10)] {
            let c = tmds_phy_for(&RK3399_TMDS_PHY, hz).unwrap();
            assert_eq!((c.txterm, c.vlev_ctrl, c.cksymtx_ctrl), (term, level << 5 | level, 0x8009));
            let drop = if term == 7 { 0 } else { 500 * (8 - u32::from(term)) / 8 / 2 };
            assert_eq!(3300 - 500 - drop, millivolts);
        }
    }

    /// A PHY I2C master that answers every operation with `status` (the status register is
    /// write-1-to-clear).
    fn phy_master(status: u32) -> RegSim {
        let s = RegSim::new();
        s.on_write(move |r, off, v| match off / 4 {
            reg::IH_I2CMPHY_STAT0 => {
                r.set(off, r.get(off) & !v);
                true
            }
            reg::PHY_I2CM_OPERATION => {
                r.set(reg::IH_I2CMPHY_STAT0 * 4, status);
                false
            }
            _ => false,
        });
        s
    }

    #[test]
    fn phy_i2c_read_back_nack_and_timeout() {
        let (s, phy_log) = sim(edid_1080p(), true);
        let h = Hdmi::new(s.clone());
        let clock = FakeClock::default();
        h.phy_i2c_write(&clock, phy_reg::CKSYMTXCTRL, 0x1234).unwrap();
        s.clear_log();
        assert_eq!(h.phy_i2c_read(&clock, phy_reg::CKSYMTXCTRL), Ok(0x1234), "high byte from DATAI_1, low from DATAI_0");
        assert_eq!((s.get(reg::PHY_I2CM_DATAI_1 * 4), s.get(reg::PHY_I2CM_DATAI_0 * 4)), (0x12, 0x34));
        let w = s.writes();
        for (r, v) in [(reg::PHY_I2CM_SLAVE, PHY_I2C_ADDR), (reg::PHY_I2CM_ADDRESS, 0x09), (reg::PHY_I2CM_OPERATION, bits::PHY_I2CM_OP_READ)] {
            assert!(w.contains(&(r * 4, v)), "register {r:#x} = {v:#x}");
        }
        assert_eq!((s.get(reg::IH_I2CMPHY_STAT0 * 4), phy_log.borrow().len()), (0, 1), "status cleared; a read is no write");
        assert_eq!(h.phy_i2c_read(&clock, phy_reg::TXTERM), Ok(0), "a register never written reads its reset value here");

        let nack = phy_master(bits::I2CM_ERROR);
        assert_eq!(Hdmi::new(nack.clone()).phy_i2c_read(&clock, phy_reg::GMPCTRL), Err(HdmiError::PhyI2cNack { reg: 0x15 }));
        assert_eq!(nack.get(reg::IH_I2CMPHY_STAT0 * 4), 0, "error status cleared");
        let t0 = clock.now.get();
        assert_eq!(Hdmi::new(phy_master(0)).phy_i2c_read(&clock, phy_reg::VLEVCTRL), Err(HdmiError::PhyI2cTimeout));
        assert!(clock.now.get() - t0 >= 2 * MS, "gave up after the bounded wait");
    }
}
