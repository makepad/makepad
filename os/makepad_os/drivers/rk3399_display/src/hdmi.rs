//! The RK3399's HDMI transmitter (Synopsys DesignWare HDMI TX at 0xff94_0000) and its TMDS PHY.
//!
//! The core's registers are bytes, spaced 4 bytes apart on this SoC (`offset = reg * 4`). This
//! module covers what a desktop output needs: hot-plug detection, EDID over the core's DDC master,
//! the frame composer for a progressive RGB 4:4:4 8-bit mode (default CEA 1920x1080@60), and the
//! TMDS PHY bring-up through the PHY's I2C master.
//!
//! The PHY's analog settings (charge pump, PLL divider, current, termination, swing) depend on the
//! board's routing; they come in as a [`TmdsPhyConfig`] the board supplies for each pixel clock.

use crate::board::Timing;
use crate::mmio::poll;
use alloc::vec::Vec;
use makepad_os_core::drv::{Clock, Mmio};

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
    pub const PHY_I2CM_OPERATION: u32 = 0x3026;
    pub const MC_CLKDIS: u32 = 0x4001;
    pub const MC_SWRSTZ: u32 = 0x4002;
    pub const MC_FLOWCTRL: u32 = 0x4004;
    pub const MC_PHYRSTZ: u32 = 0x4005;
    pub const MC_HEACPHY_RST: u32 = 0x4007;
    pub const I2CM_SLAVE: u32 = 0x7e00;
    pub const I2CM_ADDRESS: u32 = 0x7e01;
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
    PhyNoLock,
    Edid(EdidError),
}

// --- EDID ---------------------------------------------------------------------------------------------

pub const EDID_HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdidError {
    Header,
    Checksum,
    NoTiming,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdidInfo {
    pub manufacturer: [u8; 3],
    pub product: u16,
    pub version: (u8, u8),
    pub extensions: u8,
    pub preferred: Timing,
}

/// A detailed timing descriptor (18 bytes) as a [`Timing`]; `None` for a display descriptor.
pub fn parse_dtd(d: &[u8]) -> Option<Timing> {
    let pclk = u16::from_le_bytes([d[0], d[1]]);
    if pclk == 0 {
        return None;
    }
    let hactive = u32::from(d[2]) | u32::from(d[4] >> 4) << 8;
    let hblank = u32::from(d[3]) | u32::from(d[4] & 0xf) << 8;
    let vactive = u32::from(d[5]) | u32::from(d[7] >> 4) << 8;
    let vblank = u32::from(d[6]) | u32::from(d[7] & 0xf) << 8;
    let hfp = u32::from(d[8]) | u32::from(d[11] >> 6) << 8;
    let hsync = u32::from(d[9]) | u32::from((d[11] >> 4) & 3) << 8;
    let vfp = u32::from(d[10] >> 4) | u32::from((d[11] >> 2) & 3) << 4;
    let vsync = u32::from(d[10] & 0xf) | u32::from(d[11] & 3) << 4;
    let flags = d[17];
    Some(Timing {
        pixel_hz: u64::from(pclk) * 10_000,
        hactive,
        hfp,
        hsync,
        hbp: hblank.saturating_sub(hfp + hsync),
        vactive,
        vfp,
        vsync,
        vbp: vblank.saturating_sub(vfp + vsync),
        // Digital separate sync: bit 2 vsync +, bit 1 hsync +.
        hsync_high: flags & 0x18 == 0x18 && flags & 0x02 != 0,
        vsync_high: flags & 0x18 == 0x18 && flags & 0x04 != 0,
    })
}

pub fn parse_edid(b: &[u8; 128]) -> Result<EdidInfo, EdidError> {
    if b[..8] != EDID_HEADER {
        return Err(EdidError::Header);
    }
    if b.iter().fold(0u8, |s, &x| s.wrapping_add(x)) != 0 {
        return Err(EdidError::Checksum);
    }
    let id = u16::from_be_bytes([b[8], b[9]]);
    let letter = |s: u16| b'A' - 1 + ((id >> s) & 0x1f) as u8;
    let preferred = (0..4).find_map(|i| parse_dtd(&b[0x36 + 18 * i..0x36 + 18 * (i + 1)])).ok_or(EdidError::NoTiming)?;
    Ok(EdidInfo { manufacturer: [letter(10), letter(5), letter(0)], product: u16::from_le_bytes([b[10], b[11]]), version: (b[18], b[19]), extensions: b[126], preferred })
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

    fn ddc_byte(&self, clock: &impl Clock, block: u8, i: u8) -> Result<u8, HdmiError> {
        let offset = (block & 1) * 128 + i;
        self.wr(reg::I2CM_ADDRESS, u32::from(offset));
        if block >= 2 {
            self.wr(reg::I2CM_SEGPTR, u32::from(block / 2));
            self.wr(reg::I2CM_OPERATION, bits::I2CM_OP_READ_EXT);
        } else {
            self.wr(reg::I2CM_OPERATION, bits::I2CM_OP_READ);
        }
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
        Ok(self.rd(reg::I2CM_DATAI))
    }

    /// One 128-byte EDID block over DDC (standard mode).
    pub fn read_edid_block(&self, clock: &impl Clock, block: u8) -> Result<[u8; 128], HdmiError> {
        self.wr(reg::I2CM_SOFTRSTZ, 0);
        self.wr(reg::I2CM_DIV, 0);
        self.wr(reg::I2CM_SLAVE, DDC_ADDR);
        self.wr(reg::I2CM_SEGADDR, DDC_SEGMENT_ADDR);
        let mut b = [0u8; 128];
        for (i, x) in b.iter_mut().enumerate() {
            *x = self.ddc_byte(clock, block, i as u8)?;
        }
        Ok(b)
    }

    /// The base block parsed, plus the raw extension blocks.
    pub fn read_edid(&self, clock: &impl Clock) -> Result<(EdidInfo, Vec<[u8; 128]>), HdmiError> {
        if !self.connected() {
            return Err(HdmiError::NotConnected);
        }
        let base = self.read_edid_block(clock, 0)?;
        let info = parse_edid(&base).map_err(HdmiError::Edid)?;
        let mut ext = Vec::new();
        for n in 1..=info.extensions {
            ext.push(self.read_edid_block(clock, n)?);
        }
        Ok((info, ext))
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

    fn phy_i2c_write(&self, clock: &impl Clock, r: u8, v: u16) -> Result<(), HdmiError> {
        self.wr(reg::IH_I2CMPHY_STAT0, 0xff);
        self.wr(reg::PHY_I2CM_SLAVE, PHY_I2C_ADDR);
        self.wr(reg::PHY_I2CM_ADDRESS, u32::from(r));
        self.wr(reg::PHY_I2CM_DATAO_1, u32::from(v >> 8));
        self.wr(reg::PHY_I2CM_DATAO_0, u32::from(v & 0xff));
        self.wr(reg::PHY_I2CM_OPERATION, bits::PHY_I2CM_OP_WRITE);
        if poll(clock, 2 * MS, 10_000, || u32::from(self.rd(reg::IH_I2CMPHY_STAT0)) & bits::I2CM_DONE != 0) {
            self.wr(reg::IH_I2CMPHY_STAT0, bits::I2CM_DONE | bits::I2CM_ERROR);
            Ok(())
        } else {
            Err(HdmiError::PhyI2cTimeout)
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmio::sim::{FakeClock, RegSim};
    use alloc::rc::Rc;
    use core::cell::RefCell;

    /// An EDID base block with a 1080p60 preferred timing, manufacturer "MKP", product 0x1234.
    fn edid_1080p() -> [u8; 128] {
        let mut b = [0u8; 128];
        b[..8].copy_from_slice(&EDID_HEADER);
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

    /// A DW-HDMI register model: DDC reads from an EDID ROM, PHY I2C completes at once, the PHY
    /// locks when powered.
    fn sim(edid: [u8; 128], connected: bool) -> (RegSim, Rc<RefCell<Vec<(u8, u16)>>>) {
        let s = RegSim::new();
        let phy_log = Rc::new(RefCell::new(Vec::new()));
        let log = phy_log.clone();
        s.set(reg::PHY_STAT0 * 4, if connected { bits::PHY_HPD } else { 0 });
        s.on_write(move |r, off, v| {
            match off / 4 {
                reg::I2CM_OPERATION => {
                    let a = r.get(reg::I2CM_ADDRESS * 4) as usize;
                    r.set(reg::I2CM_DATAI * 4, u32::from(edid[a % 128]));
                    r.set(reg::IH_I2CM_STAT0 * 4, if a < 128 { bits::I2CM_DONE } else { bits::I2CM_ERROR });
                }
                reg::IH_I2CM_STAT0 | reg::IH_I2CMPHY_STAT0 | reg::IH_PHY_STAT0 => {
                    r.set(off, r.get(off) & !v);
                    return true;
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
    fn edid_parse_finds_the_preferred_timing() {
        let e = parse_edid(&edid_1080p()).unwrap();
        assert_eq!(&e.manufacturer, b"MKP");
        assert_eq!((e.product, e.version, e.extensions), (0x1234, (1, 3), 0));
        assert_eq!(e.preferred, Timing::CEA_1080P60, "the CEA 1080p60 descriptor");
        let mut bad = edid_1080p();
        bad[20] ^= 1;
        assert_eq!(parse_edid(&bad), Err(EdidError::Checksum));
        bad = edid_1080p();
        bad[0] = 1;
        assert_eq!(parse_edid(&bad), Err(EdidError::Header));
        assert_eq!(parse_dtd(&[0; 18]), None, "display descriptor");
    }

    #[test]
    fn edid_over_ddc_and_hotplug() {
        let (s, _) = sim(edid_1080p(), true);
        let mut h = Hdmi::new(s.clone());
        h.init_irqs();
        assert_eq!(s.get(reg::IH_MUTE * 4), 0, "global interrupt unmuted");
        assert_eq!(s.get(reg::IH_MUTE_PHY_STAT0 * 4), 0xfe, "only HPD unmuted");
        let clock = FakeClock::default();
        let (info, ext) = h.read_edid(&clock).unwrap();
        assert_eq!((info.preferred, ext.len()), (Timing::CEA_1080P60, 0));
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
        // A PHY I2C master that never reports done (status is write-1-to-clear).
        let s3 = RegSim::new();
        s3.on_write(|r, off, v| {
            if off / 4 == reg::IH_I2CMPHY_STAT0 {
                r.set(off, r.get(off) & !v);
                return true;
            }
            false
        });
        assert_eq!(Hdmi::new(s3).set_mode(&clock, &Timing::CEA_1080P60, &phy), Err(HdmiError::PhyI2cTimeout));
    }
}
