//! The RK3399's HDMI transmitter (Synopsys DesignWare HDMI TX at 0xff94_0000) and its TMDS PHY.
//!
//! The core's registers are bytes, spaced 4 bytes apart on this SoC (`offset = reg * 4`). This
//! module covers what a desktop output needs: hot-plug detection, EDID over the core's DDC master
//! (parsed by `makepad_os_core::edid`), the frame composer for a progressive RGB 4:4:4 8-bit mode
//! (default CEA 1920x1080@60), and the TMDS PHY bring-up through the PHY's I2C master.
//!
//! The DDC master is register-style: one transaction writes a slave register address and one
//! data byte, or writes an address and reads one byte back (with an E-DDC segment pointer in
//! hardware). [`HdmiDdc`] offers exactly that as a `DdcBus`, which covers EDID; a DDC/CI
//! message (a 5 or 7 byte write, a plain 11 byte read) does not fit it and is refused with
//! `DdcError::BusIo` rather than split into transactions a monitor would misread.
//!
//! The PHY's analog settings (charge pump, PLL divider, current, termination, swing) depend on the
//! board's routing; they come in as a [`TmdsPhyConfig`] the board supplies for each pixel clock.

use crate::board::Timing;
use crate::mmio::poll;
use makepad_os_core::ddc_ci::{DdcBus, DdcError};
use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_core::edid::{parse_edid_blocks, DisplayMode, EdidError, ParsedEdid, MAX_EDID_BLOCKS};

pub const HDMI_BASE: u64 = 0xff94_0000;

pub mod reg {
    pub const DESIGN_ID: u32 = 0x0000;
    pub const REVISION_ID: u32 = 0x0001;
    pub const PRODUCT_ID0: u32 = 0x0002;
    pub const PRODUCT_ID1: u32 = 0x0003;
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
}

pub mod bits {
    pub const PHY_HPD: u32 = 1 << 1;
    pub const PHY_TX_LOCK: u32 = 1 << 0;
    /// IH_PHY_STAT0 / IH_MUTE_PHY_STAT0: HPD change.
    pub const IH_PHY_HPD: u32 = 1 << 0;
    pub const I2CM_ERROR: u32 = 1 << 0;
    pub const I2CM_DONE: u32 = 1 << 1;
    pub const I2CM_OP_READ: u32 = 0x01;
    pub const I2CM_OP_READ_EXT: u32 = 0x02;
    pub const I2CM_OP_WRITE: u32 = 0x10;
    pub const PHY_I2CM_OP_READ: u32 = 0x01;
    pub const PHY_I2CM_OP_WRITE: u32 = 0x10;
    /// PHY_CONF0.
    pub const CONF0_TXPWRON: u32 = 1 << 3;
    pub const CONF0_ENHPDRXSENSE: u32 = 1 << 2;
    pub const CONF0_PDDQ: u32 = 1 << 4;
    pub const CONF0_SELDATAENPOL: u32 = 1 << 1;
    pub const PHY_TST0_TESTCLR: u32 = 1 << 5;
    /// MC_CLKDIS: audio, CSC, CEC and HDCP clocks off; pixel and TMDS on.
    pub const CLKDIS_VIDEO_ONLY: u32 = 0x78;
}

pub const DDC_ADDR: u32 = 0x50;
pub const DDC_SEGMENT_ADDR: u32 = 0x30;
pub const PHY_I2C_ADDR: u32 = 0x69;
const MS: u64 = 1_000_000;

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
    table.iter().filter(|(max, _)| pixel_hz <= *max).min_by_key(|(max, _)| *max).map(|(_, c)| *c)
}

impl TmdsPhyConfig {
    /// PHY I2C writes in order.
    pub fn writes(&self) -> [(u8, u16); 7] {
        use phy_reg::*;
        [(PLLPHBYCTRL, 0), (CPCE_CTRL, self.cpce_ctrl), (GMPCTRL, self.gmp_ctrl), (CURRCTRL, self.curr_ctrl), (TXTERM, self.txterm), (CKSYMTXCTRL, self.cksymtx_ctrl), (VLEVCTRL, self.vlev_ctrl)]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HdmiError {
    NotConnected,
    DdcNack { offset: u8 },
    DdcTimeout,
    PhyI2cTimeout,
    /// The PHY's I2C master reported an error (no ACK) for this PHY register.
    PhyI2cNack { reg: u8 },
    PhyNoLock,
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

    /// All interrupt sources muted except the PHY's HPD change.
    pub fn init_irqs(&mut self) {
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

    /// Takes a pending hot-plug change; returns the new state. The polarity flips so the next
    /// edge raises the interrupt again.
    pub fn take_hotplug(&mut self) -> Option<bool> {
        if u32::from(self.rd(reg::IH_PHY_STAT0)) & bits::IH_PHY_HPD == 0 {
            return None;
        }
        let now = self.connected();
        self.hpd_level = !now;
        self.wr(reg::PHY_POL0, if self.hpd_level { bits::PHY_HPD } else { 0 });
        self.wr(reg::IH_PHY_STAT0, bits::IH_PHY_HPD);
        Some(now)
    }

    /// Starts one DDC master operation and waits for its end; NACK or timeout as errors.
    fn i2cm_op(&self, clock: &impl Clock, op: u32, offset: u8) -> Result<(), HdmiError> {
        self.wr(reg::I2CM_OPERATION, op);
        let mut st = 0;
        if !poll(clock, 10 * MS, 20_000, || {
            st = u32::from(self.rd(reg::IH_I2CM_STAT0));
            st & (bits::I2CM_DONE | bits::I2CM_ERROR) != 0
        }) {
            return Err(HdmiError::DdcTimeout);
        }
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

    /// One byte at `offset` of `slave` (after `i2cm_setup`), through E-DDC segment `segment`
    /// when it is not 0.
    fn i2cm_read_byte(&self, clock: &impl Clock, segment: u8, offset: u8) -> Result<u8, HdmiError> {
        self.wr(reg::I2CM_ADDRESS, u32::from(offset));
        if segment != 0 {
            self.wr(reg::I2CM_SEGPTR, u32::from(segment));
            self.i2cm_op(clock, bits::I2CM_OP_READ_EXT, offset)?;
        } else {
            self.i2cm_op(clock, bits::I2CM_OP_READ, offset)?;
        }
        Ok(self.rd(reg::I2CM_DATAI))
    }

    /// One 128-byte EDID block over DDC (standard mode).
    pub fn read_edid_block(&self, clock: &impl Clock, block: u8) -> Result<[u8; 128], HdmiError> {
        self.i2cm_setup(DDC_ADDR as u8);
        let mut b = [0u8; 128];
        for (i, x) in b.iter_mut().enumerate() {
            *x = self.i2cm_read_byte(clock, block / 2, (block & 1) * 128 + i as u8)?;
        }
        Ok(b)
    }

    /// The sink's EDID: the base block and the extensions it announces, parsed.
    pub fn read_edid(&self, clock: &impl Clock) -> Result<ParsedEdid, HdmiError> {
        if !self.connected() {
            return Err(HdmiError::NotConnected);
        }
        let mut blocks = [[0u8; 128]; MAX_EDID_BLOCKS];
        blocks[0] = self.read_edid_block(clock, 0)?;
        let n = (1 + usize::from(blocks[0][126])).min(MAX_EDID_BLOCKS);
        for b in 1..n {
            blocks[b] = self.read_edid_block(clock, b as u8)?;
        }
        parse_edid_blocks(&blocks[..n]).map_err(HdmiError::Edid)
    }

    /// The DDC master as a `DdcBus` (see the module comment for what it can carry).
    pub fn ddc<'a, C: Clock>(&'a self, clock: &'a C) -> HdmiDdc<'a, M, C> {
        HdmiDdc { hdmi: self, clock, segment: 0 }
    }

    /// Frame composer input timing (HDMI mode, DE active high).
    pub fn set_frame_composer(&self, t: &Timing) {
        let conf = (t.vsync_high as u32) << 6 | (t.hsync_high as u32) << 5 | 1 << 4 | 1 << 3;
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
    /// from `PHY_I2CM_DATAI_1`, low byte from `PHY_I2CM_DATAI_0`. Used to capture a board's
    /// live PHY settings (see `phy_reg`) before choosing its [`TmdsPhyConfig`] table.
    pub fn phy_i2c_read(&self, clock: &impl Clock, r: u8) -> Result<u16, HdmiError> {
        self.wr(reg::IH_I2CMPHY_STAT0, 0xff);
        self.wr(reg::PHY_I2CM_SLAVE, PHY_I2C_ADDR);
        self.wr(reg::PHY_I2CM_ADDRESS, u32::from(r));
        self.phy_i2cm_op(clock, r, bits::PHY_I2CM_OP_READ)?;
        Ok(u16::from(self.rd(reg::PHY_I2CM_DATAI_1)) << 8 | u16::from(self.rd(reg::PHY_I2CM_DATAI_0)))
    }

    /// TMDS PHY off: transmitter powered down, PHY in power-down (PDDQ). `set_mode` powers it
    /// up again.
    pub fn phy_power_down(&self) {
        self.wr(reg::PHY_CONF0, bits::CONF0_SELDATAENPOL | bits::CONF0_PDDQ);
    }

    /// Video path for `t` (RGB 4:4:4 8-bit, no colour conversion) and the TMDS PHY.
    pub fn set_mode(&self, clock: &impl Clock, t: &Timing, phy: &TmdsPhyConfig) -> Result<(), HdmiError> {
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

        // PHY: power down, reset, configure, power up, wait for the PLL.
        let base = bits::CONF0_SELDATAENPOL;
        self.wr(reg::PHY_CONF0, base | bits::CONF0_PDDQ);
        self.wr(reg::MC_PHYRSTZ, 1);
        self.wr(reg::MC_PHYRSTZ, 0);
        self.wr(reg::MC_HEACPHY_RST, 1);
        self.wr(reg::PHY_TST0, bits::PHY_TST0_TESTCLR);
        self.wr(reg::PHY_TST0, 0);
        for (r, v) in phy.writes() {
            self.phy_i2c_write(clock, r, v)?;
        }
        self.wr(reg::PHY_CONF0, base | bits::CONF0_TXPWRON | bits::CONF0_ENHPDRXSENSE);
        if !poll(clock, 5 * MS, 100_000, || u32::from(self.rd(reg::PHY_STAT0)) & bits::PHY_TX_LOCK != 0) {
            return Err(HdmiError::PhyNoLock);
        }
        self.wr(reg::MC_CLKDIS, bits::CLKDIS_VIDEO_ONLY);
        // Soft-reset the TMDS clock domain so the new timing starts clean.
        self.wr(reg::MC_SWRSTZ, !0x02);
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
        h.i2cm_op(self.clock, bits::I2CM_OP_WRITE, *reg_addr).map_err(ddc_err)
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
        for (i, b) in read.iter_mut().enumerate() {
            *b = self.hdmi.i2cm_read_byte(self.clock, segment, *offset + i as u8).map_err(ddc_err)?;
        }
        Ok(())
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

    /// A DW-HDMI register model: DDC reads from an EDID ROM (no extension: a segment read
    /// NACKs), DDC writes complete, PHY I2C completes at once (a read returns the register's
    /// last written value), the PHY locks when powered.
    pub(crate) fn sim(edid: [u8; 128], connected: bool) -> (RegSim, Rc<RefCell<Vec<(u8, u16)>>>) {
        let s = RegSim::new();
        let phy_log = Rc::new(RefCell::new(Vec::new()));
        let log = phy_log.clone();
        s.set(reg::PHY_STAT0 * 4, if connected { bits::PHY_HPD } else { 0 });
        s.on_write(move |r, off, v| {
            match off / 4 {
                reg::I2CM_OPERATION if v == bits::I2CM_OP_WRITE => r.set(reg::IH_I2CM_STAT0 * 4, bits::I2CM_DONE),
                reg::I2CM_OPERATION => {
                    let a = r.get(reg::I2CM_ADDRESS * 4) as usize;
                    let ok = a < 128 && v == bits::I2CM_OP_READ && r.get(reg::I2CM_SLAVE * 4) == DDC_ADDR;
                    r.set(reg::I2CM_DATAI * 4, u32::from(edid[a % 128]));
                    r.set(reg::IH_I2CM_STAT0 * 4, if ok { bits::I2CM_DONE } else { bits::I2CM_ERROR });
                }
                reg::IH_I2CM_STAT0 | reg::IH_I2CMPHY_STAT0 | reg::IH_PHY_STAT0 => {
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
                    let lock = v & bits::CONF0_TXPWRON != 0 && v & bits::CONF0_PDDQ == 0;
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
    fn edid_over_ddc_and_hotplug() {
        let (s, _) = sim(edid_1080p(), true);
        let mut h = Hdmi::new(s.clone());
        h.init_irqs();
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
        assert_eq!(g(reg::FC_INVIDCONF), 0x78, "+hsync +vsync, DE high, HDMI, progressive");
        assert_eq!([g(reg::FC_INHACTV0), g(reg::FC_INHACTV1), g(reg::FC_INHBLANK0), g(reg::FC_INHBLANK1)], [0x80, 0x07, 0x18, 0x01], "1920 / 280");
        assert_eq!([g(reg::FC_INVACTV0), g(reg::FC_INVACTV1), g(reg::FC_INVBLANK)], [0x38, 0x04, 45]);
        assert_eq!([g(reg::FC_HSYNCINDELAY0), g(reg::FC_HSYNCINWIDTH0), g(reg::FC_VSYNCINDELAY), g(reg::FC_VSYNCINWIDTH)], [88, 44, 4, 5]);
        assert_eq!(*phy_log.borrow(), phy.writes().to_vec(), "PHY configured over its I2C master");
        assert_eq!(g(reg::MC_CLKDIS), 0x78);
        assert_eq!(g(reg::PHY_CONF0), 0x0e, "powered: TXPWRON, HPD sense, data-enable polarity");

        // A PHY that never locks.
        let s2 = RegSim::new();
        s2.on_write(|r, off, _| {
            if off / 4 == reg::PHY_I2CM_OPERATION {
                r.set(reg::IH_I2CMPHY_STAT0 * 4, bits::I2CM_DONE);
            }
            false
        });
        assert_eq!(Hdmi::new(s2).set_mode(&clock, &Timing::CEA_1080P60, &phy), Err(HdmiError::PhyNoLock));
        // A PHY I2C master that never reports done.
        assert_eq!(Hdmi::new(phy_master(0)).set_mode(&clock, &Timing::CEA_1080P60, &phy), Err(HdmiError::PhyI2cTimeout));
        h.phy_power_down();
        assert_eq!(g(reg::PHY_CONF0), bits::CONF0_SELDATAENPOL | bits::CONF0_PDDQ, "transmitter off, PHY in PDDQ");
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
        h.phy_i2c_write(&clock, phy_reg::CKSYMTXCTRL, 0x802b).unwrap();
        s.clear_log();
        assert_eq!(h.phy_i2c_read(&clock, phy_reg::CKSYMTXCTRL), Ok(0x802b), "high byte from DATAI_1, low from DATAI_0");
        assert_eq!((s.get(reg::PHY_I2CM_DATAI_1 * 4), s.get(reg::PHY_I2CM_DATAI_0 * 4)), (0x80, 0x2b));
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
