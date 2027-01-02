//! The RK3399's Gigabit Ethernet MAC (Synopsys DesignWare GMAC at 0xfe30_0000), as the board
//! wires it: RMII to a 10/100 PHY at MDIO address 0, the 50 MHz reference clock coming in from
//! the PHY side (`clkin_gmac`), PHY reset on GPIO3_B7 (active low; hold 10 ms, then 50 ms before
//! the first access).
//!
//! Data path: two descriptor rings in one DMA buffer, enhanced 16-byte descriptors, one
//! 1536-byte packet buffer per descriptor. [`Gmac::send`] copies a frame into the next free TX
//! buffer and hands it to the DMA; [`Gmac::recv`] copies the next received frame out (FCS
//! stripped) and gives the descriptor back. Both are non-blocking and allocation-free.

use crate::mmio::{hiword, poll};
use crate::{GpioBus, Pin};
use makepad_os_core::drv::{Clock, DmaMem, Mmio};

pub const GMAC_BASE: u64 = 0xfe30_0000;
pub const PHY_RESET: Pin = Pin::new(3, 'B', 7);
pub const PHY_ADDR: u8 = 0;
pub const PHY_RESET_HOLD_NS: u64 = 10_000_000;
pub const PHY_RESET_WAIT_NS: u64 = 50_000_000;
/// The board's RGMII delay-line values (kept programmed; RMII leaves the delay lines off).
pub const TX_DELAY: u8 = 0x1e;
pub const RX_DELAY: u8 = 0x16;

pub mod reg {
    pub const MAC_CONFIG: u32 = 0x0000;
    pub const MAC_FRAME_FILTER: u32 = 0x0004;
    pub const MII_ADDR: u32 = 0x0010;
    pub const MII_DATA: u32 = 0x0014;
    pub const FLOW_CTRL: u32 = 0x0018;
    pub const VERSION: u32 = 0x0020;
    pub const INT_STATUS: u32 = 0x0038;
    pub const INT_MASK: u32 = 0x003c;
    pub const ADDR0_HIGH: u32 = 0x0040;
    pub const ADDR0_LOW: u32 = 0x0044;
    pub const DMA_BUS_MODE: u32 = 0x1000;
    pub const DMA_TX_POLL: u32 = 0x1004;
    pub const DMA_RX_POLL: u32 = 0x1008;
    pub const DMA_RX_BASE: u32 = 0x100c;
    pub const DMA_TX_BASE: u32 = 0x1010;
    pub const DMA_STATUS: u32 = 0x1014;
    pub const DMA_OP_MODE: u32 = 0x1018;
    pub const DMA_INTR_EN: u32 = 0x101c;
    pub const DMA_CUR_TX_DESC: u32 = 0x1048;
    pub const DMA_CUR_RX_DESC: u32 = 0x104c;
    /// GRF: interface select, RMII mode and speed; delay lines.
    pub const GRF_SOC_CON5: u32 = 0xc214;
    pub const GRF_SOC_CON6: u32 = 0xc218;
}

pub mod bits {
    pub const CFG_RE: u32 = 1 << 2;
    pub const CFG_TE: u32 = 1 << 3;
    pub const CFG_ACS: u32 = 1 << 7;
    pub const CFG_DM: u32 = 1 << 11;
    pub const CFG_FES: u32 = 1 << 14;
    pub const CFG_PS: u32 = 1 << 15;
    pub const FILTER_PR: u32 = 1 << 0;
    /// Pass all multicast.
    pub const FILTER_PM: u32 = 1 << 4;
    pub const MII_BUSY: u32 = 1 << 0;
    pub const MII_WRITE: u32 = 1 << 1;
    pub const ADDR_AE: u32 = 1 << 31;
    pub const BUS_SWR: u32 = 1 << 0;
    pub const BUS_PBL_8: u32 = 8 << 8;
    pub const BUS_FB: u32 = 1 << 16;
    pub const BUS_AAL: u32 = 1 << 25;
    pub const OP_SR: u32 = 1 << 1;
    pub const OP_ST: u32 = 1 << 13;
    pub const OP_TSF: u32 = 1 << 21;
    pub const OP_RSF: u32 = 1 << 25;
    pub const ST_TI: u32 = 1 << 0;
    pub const ST_TU: u32 = 1 << 2;
    pub const ST_RI: u32 = 1 << 6;
    pub const ST_RU: u32 = 1 << 7;
    pub const ST_AIS: u32 = 1 << 15;
    pub const ST_NIS: u32 = 1 << 16;
    pub const INTR_DEFAULT: u32 = ST_TI | ST_RI | ST_RU | ST_AIS | ST_NIS;
}

/// Descriptor bits (enhanced format, 16 bytes).
pub mod desc {
    pub const OWN: u32 = 1 << 31;
    pub const TX_IC: u32 = 1 << 30;
    pub const TX_LS: u32 = 1 << 29;
    pub const TX_FS: u32 = 1 << 28;
    pub const TX_TER: u32 = 1 << 21;
    pub const TX_ES: u32 = 1 << 15;
    pub const RX_ES: u32 = 1 << 15;
    pub const RX_FS: u32 = 1 << 9;
    pub const RX_LS: u32 = 1 << 8;
    pub const RX_FL_SHIFT: u32 = 16;
    pub const RX_FL_MASK: u32 = 0x3fff;
    pub const RX_RER: u32 = 1 << 15;
    pub const LEN: usize = 16;
}

pub mod mii {
    pub const BMCR: u8 = 0;
    pub const BMSR: u8 = 1;
    pub const PHYID1: u8 = 2;
    pub const PHYID2: u8 = 3;
    pub const ANAR: u8 = 4;
    pub const ANLPAR: u8 = 5;
    pub const BMCR_RESET: u16 = 1 << 15;
    pub const BMCR_ANENABLE: u16 = 1 << 12;
    pub const BMCR_ANRESTART: u16 = 1 << 9;
    pub const BMSR_LINK: u16 = 1 << 2;
    pub const BMSR_ANEGCOMPLETE: u16 = 1 << 5;
    pub const ADV_10HALF: u16 = 1 << 5;
    pub const ADV_10FULL: u16 = 1 << 6;
    pub const ADV_100HALF: u16 = 1 << 7;
    pub const ADV_100FULL: u16 = 1 << 8;
    pub const ADV_CSMA: u16 = 0x0001;
    pub const ADV_ALL: u16 = ADV_CSMA | ADV_10HALF | ADV_10FULL | ADV_100HALF | ADV_100FULL;
}

pub const BUF_LEN: usize = 1536;
pub const MAX_FRAME: usize = 1518;
pub const FCS_LEN: usize = 4;

/// Where the rings and buffers sit in the DMA buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingLayout {
    pub n_tx: usize,
    pub n_rx: usize,
}

impl RingLayout {
    pub const fn tx_desc(&self, i: usize) -> usize {
        i * desc::LEN
    }
    pub const fn rx_desc(&self, i: usize) -> usize {
        (self.n_tx + i) * desc::LEN
    }
    const fn bufs(&self) -> usize {
        ((self.n_tx + self.n_rx) * desc::LEN).div_ceil(64) * 64
    }
    pub const fn tx_buf(&self, i: usize) -> usize {
        self.bufs() + i * BUF_LEN
    }
    pub const fn rx_buf(&self, i: usize) -> usize {
        self.bufs() + (self.n_tx + i) * BUF_LEN
    }
    pub const fn bytes(&self) -> usize {
        self.bufs() + (self.n_tx + self.n_rx) * BUF_LEN
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GmacError {
    /// The DMA soft reset never finished: no RMII reference clock.
    ResetTimeout,
    MdioTimeout,
    /// PHY ID 0 or all ones at address 0.
    NoPhy,
    /// The DMA buffer is smaller than the layout or not 32-bit addressable.
    BadDmaBuffer,
    FrameTooLong,
    TxFull,
    LinkDown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RxError {
    /// Receive error or a frame split over buffers (longer than a buffer): dropped.
    Bad { status: u32 },
    /// The caller's buffer is too small: dropped.
    TooSmall { len: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Link {
    pub up: bool,
    pub speed_100: bool,
    pub full_duplex: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GmacConfig {
    pub mac: [u8; 6],
    /// The MAC's CSR clock (pclk_gmac), for the MDC divider.
    pub csr_hz: u64,
    pub layout: RingLayout,
    pub promiscuous: bool,
}

/// MDC clock range field for a CSR clock (MDC must stay below 2.5 MHz).
pub const fn mdc_range(csr_hz: u64) -> u32 {
    match csr_hz {
        0..=34_999_999 => 2,
        35_000_000..=59_999_999 => 3,
        60_000_000..=99_999_999 => 0,
        100_000_000..=149_999_999 => 1,
        150_000_000..=249_999_999 => 4,
        _ => 5,
    }
}

/// Speed and duplex from what both sides advertise (best common mode).
pub const fn resolve(local: u16, partner: u16) -> (bool, bool) {
    let c = local & partner;
    if c & mii::ADV_100FULL != 0 {
        (true, true)
    } else if c & mii::ADV_100HALF != 0 {
        (true, false)
    } else if c & mii::ADV_10FULL != 0 {
        (false, true)
    } else {
        (false, false)
    }
}

pub struct Gmac<M: Mmio, G: Mmio, D: DmaMem> {
    pub m: M,
    pub grf: G,
    pub mem: D,
    pub cfg: GmacConfig,
    tx_next: usize,
    tx_clean: usize,
    rx_next: usize,
    pub link: Link,
    pub phy_id: u32,
}

impl<M: Mmio, G: Mmio, D: DmaMem> Gmac<M, G, D> {
    pub fn new(m: M, grf: G, mem: D, cfg: GmacConfig) -> Self {
        Self { m, grf, mem, cfg, tx_next: 0, tx_clean: 0, rx_next: 0, link: Link { up: false, speed_100: false, full_duplex: false }, phy_id: 0 }
    }

    fn grf_speed(&self, speed_100: bool) {
        // RMII clock 25 MHz (bit 4) and MAC speed (bit 5) both follow 100 Mbit/s.
        self.grf.w32(reg::GRF_SOC_CON5, hiword(0x30, if speed_100 { 0x30 } else { 0 }));
    }

    pub fn mdio_read(&self, clock: &impl Clock, r: u8) -> Result<u16, GmacError> {
        self.mii_op(clock, r, None)?;
        Ok(self.m.r32(reg::MII_DATA) as u16)
    }

    pub fn mdio_write(&self, clock: &impl Clock, r: u8, v: u16) -> Result<(), GmacError> {
        self.m.w32(reg::MII_DATA, u32::from(v));
        self.mii_op(clock, r, Some(v)).map(|_| ())
    }

    fn mii_op(&self, clock: &impl Clock, r: u8, write: Option<u16>) -> Result<(), GmacError> {
        let w = u32::from(PHY_ADDR) << 11 | u32::from(r & 0x1f) << 6 | mdc_range(self.cfg.csr_hz) << 2 | if write.is_some() { bits::MII_WRITE } else { 0 } | bits::MII_BUSY;
        self.m.w32(reg::MII_ADDR, w);
        if poll(clock, 10_000_000, 10_000, || self.m.r32(reg::MII_ADDR) & bits::MII_BUSY == 0) {
            Ok(())
        } else {
            Err(GmacError::MdioTimeout)
        }
    }

    /// RMII interface, PHY reset, DMA reset, rings, MAC address, PHY auto-negotiation started.
    /// The link comes up later: call [`Gmac::poll_link`] periodically.
    pub fn init<P: GpioBus>(&mut self, gpio: &mut P, clock: &impl Clock) -> Result<(), GmacError> {
        let l = self.cfg.layout;
        if self.mem.len() < l.bytes() || self.mem.bus() + l.bytes() as u64 > 1 << 32 || self.mem.bus() % 64 != 0 {
            return Err(GmacError::BadDmaBuffer);
        }
        // Interface: RMII (select 4), RMII mode on; delay lines programmed but off.
        self.grf.w32(reg::GRF_SOC_CON5, hiword(0x0e00, 4 << 9));
        self.grf.w32(reg::GRF_SOC_CON5, hiword(1 << 6, 1 << 6));
        self.grf_speed(true);
        self.grf.w32(reg::GRF_SOC_CON6, hiword(0xffff, u32::from(RX_DELAY) << 8 | u32::from(TX_DELAY)));

        gpio.set(PHY_RESET, false);
        clock.wait(PHY_RESET_HOLD_NS);
        gpio.set(PHY_RESET, true);
        clock.wait(PHY_RESET_WAIT_NS);

        self.m.w32(reg::DMA_BUS_MODE, bits::BUS_SWR);
        if !poll(clock, 100_000_000, 100_000, || self.m.r32(reg::DMA_BUS_MODE) & bits::BUS_SWR == 0) {
            return Err(GmacError::ResetTimeout);
        }
        self.m.w32(reg::DMA_BUS_MODE, bits::BUS_PBL_8 | bits::BUS_FB | bits::BUS_AAL);
        self.init_rings();
        let bus = self.mem.bus() as u32;
        self.m.w32(reg::DMA_TX_BASE, bus + l.tx_desc(0) as u32);
        self.m.w32(reg::DMA_RX_BASE, bus + l.rx_desc(0) as u32);

        let a = self.cfg.mac;
        self.m.w32(reg::ADDR0_HIGH, bits::ADDR_AE | u32::from(a[5]) << 8 | u32::from(a[4]));
        self.m.w32(reg::ADDR0_LOW, u32::from_le_bytes([a[0], a[1], a[2], a[3]]));
        self.m.w32(reg::MAC_FRAME_FILTER, if self.cfg.promiscuous { bits::FILTER_PR } else { bits::FILTER_PM });
        self.m.w32(reg::FLOW_CTRL, 0);
        self.m.w32(reg::INT_MASK, 0xffff_ffff);
        self.m.w32(reg::DMA_OP_MODE, bits::OP_TSF | bits::OP_RSF);
        self.m.w32(reg::DMA_STATUS, 0x0001_ffff);
        self.m.w32(reg::DMA_INTR_EN, bits::INTR_DEFAULT);
        self.m.w32(reg::MAC_CONFIG, bits::CFG_PS | bits::CFG_ACS);

        // PHY: identify, reset, advertise 10/100 half/full, auto-negotiate.
        let id = u32::from(self.mdio_read(clock, mii::PHYID1)?) << 16 | u32::from(self.mdio_read(clock, mii::PHYID2)?);
        if id == 0 || id == 0xffff_ffff {
            return Err(GmacError::NoPhy);
        }
        self.phy_id = id;
        self.mdio_write(clock, mii::BMCR, mii::BMCR_RESET)?;
        let mut ok = false;
        for _ in 0..50 {
            if self.mdio_read(clock, mii::BMCR)? & mii::BMCR_RESET == 0 {
                ok = true;
                break;
            }
            clock.wait(10_000_000);
        }
        if !ok {
            return Err(GmacError::MdioTimeout);
        }
        self.mdio_write(clock, mii::ANAR, mii::ADV_ALL)?;
        self.mdio_write(clock, mii::BMCR, mii::BMCR_ANENABLE | mii::BMCR_ANRESTART)?;
        Ok(())
    }

    fn init_rings(&mut self) {
        let l = self.cfg.layout;
        let bus = self.mem.bus() as u32;
        for i in 0..l.n_tx {
            let d = l.tx_desc(i);
            self.mem.w32(d, if i + 1 == l.n_tx { desc::TX_TER } else { 0 });
            self.mem.w32(d + 4, 0);
            self.mem.w32(d + 8, bus + l.tx_buf(i) as u32);
            self.mem.w32(d + 12, 0);
        }
        for i in 0..l.n_rx {
            let d = l.rx_desc(i);
            self.mem.w32(d + 4, BUF_LEN as u32 | if i + 1 == l.n_rx { desc::RX_RER } else { 0 });
            self.mem.w32(d + 8, bus + l.rx_buf(i) as u32);
            self.mem.w32(d + 12, 0);
            self.mem.w32(d, desc::OWN);
        }
        (self.tx_next, self.tx_clean, self.rx_next) = (0, 0, 0);
    }

    /// Reads the PHY's link; on a change programs MAC and GRF speed/duplex and starts or stops
    /// the DMA. Returns the link when it changed.
    pub fn poll_link(&mut self, clock: &impl Clock) -> Result<Option<Link>, GmacError> {
        // BMSR's link bit latches low: the second read is the current state.
        self.mdio_read(clock, mii::BMSR)?;
        let bmsr = self.mdio_read(clock, mii::BMSR)?;
        let up = bmsr & mii::BMSR_LINK != 0 && bmsr & mii::BMSR_ANEGCOMPLETE != 0;
        let link = if up {
            let (speed_100, full_duplex) = resolve(self.mdio_read(clock, mii::ANAR)?, self.mdio_read(clock, mii::ANLPAR)?);
            Link { up, speed_100, full_duplex }
        } else {
            Link { up: false, speed_100: false, full_duplex: false }
        };
        if link == self.link {
            return Ok(None);
        }
        self.link = link;
        let mut cfg = bits::CFG_PS | bits::CFG_ACS;
        if link.speed_100 {
            cfg |= bits::CFG_FES;
        }
        if link.full_duplex {
            cfg |= bits::CFG_DM;
        }
        let op = bits::OP_TSF | bits::OP_RSF;
        if link.up {
            self.grf_speed(link.speed_100);
            self.m.w32(reg::MAC_CONFIG, cfg | bits::CFG_TE | bits::CFG_RE);
            self.m.w32(reg::DMA_OP_MODE, op | bits::OP_ST | bits::OP_SR);
            self.m.w32(reg::DMA_RX_POLL, 1);
        } else {
            self.m.w32(reg::DMA_OP_MODE, op);
            self.m.w32(reg::MAC_CONFIG, cfg);
        }
        Ok(Some(link))
    }

    /// Frees TX descriptors the DMA has finished; returns how many frames failed.
    pub fn reclaim_tx(&mut self) -> usize {
        let l = self.cfg.layout;
        let mut errors = 0;
        while self.tx_clean != self.tx_next {
            let d0 = self.mem.r32(l.tx_desc(self.tx_clean % l.n_tx));
            if d0 & desc::OWN != 0 {
                break;
            }
            if d0 & desc::TX_ES != 0 {
                errors += 1;
            }
            self.tx_clean += 1;
        }
        errors
    }

    /// Queues one Ethernet frame (without FCS; the MAC appends it and pads short frames).
    pub fn send(&mut self, frame: &[u8]) -> Result<(), GmacError> {
        if !self.link.up {
            return Err(GmacError::LinkDown);
        }
        if frame.len() > MAX_FRAME - FCS_LEN {
            return Err(GmacError::FrameTooLong);
        }
        self.reclaim_tx();
        let l = self.cfg.layout;
        if self.tx_next - self.tx_clean >= l.n_tx {
            return Err(GmacError::TxFull);
        }
        let i = self.tx_next % l.n_tx;
        self.mem.write(l.tx_buf(i), frame);
        let d = l.tx_desc(i);
        self.mem.w32(d + 4, frame.len() as u32);
        let ter = if i + 1 == l.n_tx { desc::TX_TER } else { 0 };
        self.mem.w32(d, desc::OWN | desc::TX_IC | desc::TX_FS | desc::TX_LS | ter);
        self.tx_next += 1;
        self.m.w32(reg::DMA_TX_POLL, 1);
        Ok(())
    }

    /// The next received frame into `buf` (FCS stripped): `None` if none is waiting.
    pub fn recv(&mut self, buf: &mut [u8]) -> Option<Result<usize, RxError>> {
        let l = self.cfg.layout;
        let i = self.rx_next;
        let d = l.rx_desc(i);
        let s = self.mem.r32(d);
        if s & desc::OWN != 0 {
            return None;
        }
        let fl = ((s >> desc::RX_FL_SHIFT) & desc::RX_FL_MASK) as usize;
        let res = if s & desc::RX_ES != 0 || s & (desc::RX_FS | desc::RX_LS) != desc::RX_FS | desc::RX_LS || fl < FCS_LEN || fl > BUF_LEN {
            Err(RxError::Bad { status: s })
        } else if fl - FCS_LEN > buf.len() {
            Err(RxError::TooSmall { len: fl - FCS_LEN })
        } else {
            self.mem.read(l.rx_buf(i), &mut buf[..fl - FCS_LEN]);
            Ok(fl - FCS_LEN)
        };
        self.mem.w32(d, desc::OWN);
        self.rx_next = (i + 1) % l.n_rx;
        self.m.w32(reg::DMA_RX_POLL, 1);
        Some(res)
    }

    /// Takes and acknowledges the DMA interrupt causes.
    pub fn take_irq(&self) -> u32 {
        let s = self.m.r32(reg::DMA_STATUS) & 0x0001_ffff;
        if s != 0 {
            self.m.w32(reg::DMA_STATUS, s);
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmio::memdma::MemDma;
    use crate::mmio::sim::{FakeClock, RegSim};
    use alloc::rc::Rc;
    use alloc::vec::Vec;
    use core::cell::RefCell;

    const LAYOUT: RingLayout = RingLayout { n_tx: 4, n_rx: 4 };
    const MAC: [u8; 6] = [0x02, 0x00, 0x5e, 0x12, 0x34, 0x56];

    struct Gpio(Vec<(Pin, bool)>);
    impl GpioBus for Gpio {
        fn set(&mut self, p: Pin, h: bool) {
            self.0.push((p, h))
        }
    }

    /// A GMAC with a PHY behind MDIO and a TX DMA engine that "sends" what it owns.
    struct Board {
        regs: RegSim,
        phy: Rc<RefCell<[u16; 32]>>,
        sent: Rc<RefCell<Vec<Vec<u8>>>>,
        mem: MemDma,
    }

    fn board() -> Board {
        let regs = RegSim::new();
        let phy = Rc::new(RefCell::new([0u16; 32]));
        phy.borrow_mut()[mii::PHYID1 as usize] = 0x001c;
        phy.borrow_mut()[mii::PHYID2 as usize] = 0xc916;
        let sent = Rc::new(RefCell::new(Vec::new()));
        let mem = MemDma::new(0x1000_0000, LAYOUT.bytes());
        let (p, s, m) = (phy.clone(), sent.clone(), mem.clone());
        let tx_i = Rc::new(core::cell::Cell::new(0usize));
        regs.on_write(move |r, off, v| {
            match off {
                reg::DMA_BUS_MODE => {
                    r.set(off, v & !bits::BUS_SWR);
                    return true;
                }
                reg::MII_ADDR => {
                    let rg = ((v >> 6) & 0x1f) as usize;
                    let mut phy = p.borrow_mut();
                    if v & bits::MII_WRITE != 0 {
                        let d = r.get(reg::MII_DATA) as u16;
                        phy[rg] = if rg == 0 { d & !mii::BMCR_RESET } else { d };
                    } else {
                        r.set(reg::MII_DATA, u32::from(phy[rg]));
                    }
                    r.set(off, v & !bits::MII_BUSY);
                    return true;
                }
                reg::DMA_STATUS => {
                    r.set(off, r.get(off) & !v);
                    return true;
                }
                reg::DMA_TX_POLL => loop {
                    let i = tx_i.get();
                    let d = LAYOUT.tx_desc(i);
                    let d0 = m.r32(d);
                    if d0 & desc::OWN == 0 {
                        break;
                    }
                    let len = (m.r32(d + 4) & 0x1fff) as usize;
                    let mut f = alloc::vec![0u8; len];
                    m.read(m.r32(d + 8) as usize - 0x1000_0000, &mut f);
                    s.borrow_mut().push(f);
                    m.w32(d, d0 & !desc::OWN);
                    r.set(reg::DMA_STATUS, r.get(reg::DMA_STATUS) | bits::ST_TI | bits::ST_NIS);
                    tx_i.set(if d0 & desc::TX_TER != 0 { 0 } else { i + 1 });
                },
                _ => {}
            }
            false
        });
        Board { regs, phy, sent, mem }
    }

    fn up(b: &Board, partner: u16) {
        let mut p = b.phy.borrow_mut();
        p[mii::BMSR as usize] = mii::BMSR_LINK | mii::BMSR_ANEGCOMPLETE;
        p[mii::ANLPAR as usize] = partner;
    }

    /// The DMA receiving `f` (plus 4 FCS bytes) into RX descriptor `i`.
    fn inject(mem: &MemDma, i: usize, f: &[u8]) {
        mem.write(LAYOUT.rx_buf(i), f);
        mem.w32(LAYOUT.rx_desc(i), ((f.len() + 4) as u32) << 16 | desc::RX_FS | desc::RX_LS);
    }

    fn gmac(b: &Board, grf: &RegSim) -> Gmac<RegSim, RegSim, MemDma> {
        Gmac::new(b.regs.clone(), grf.clone(), b.mem.clone(), GmacConfig { mac: MAC, csr_hz: 100_000_000, layout: LAYOUT, promiscuous: false })
    }

    #[test]
    fn helpers() {
        assert_eq!((mdc_range(100_000_000), mdc_range(150_000_000), mdc_range(75_000_000)), (1, 4, 0));
        assert_eq!(resolve(mii::ADV_ALL, mii::ADV_100FULL | mii::ADV_10FULL), (true, true));
        assert_eq!(resolve(mii::ADV_ALL, mii::ADV_10HALF), (false, false));
        assert_eq!(resolve(mii::ADV_10FULL | mii::ADV_10HALF, mii::ADV_ALL), (false, true));
        assert_eq!((LAYOUT.rx_desc(0), LAYOUT.tx_buf(0), LAYOUT.rx_buf(1), LAYOUT.bytes()), (64, 128, 128 + 5 * BUF_LEN, 128 + 8 * BUF_LEN));
    }

    #[test]
    fn init_link_send_receive() {
        let b = board();
        let grf = RegSim::new();
        let mut g = gmac(&b, &grf);
        let clock = FakeClock::default();
        let mut gpio = Gpio(Vec::new());
        g.init(&mut gpio, &clock).unwrap();
        assert_eq!(gpio.0, vec![(PHY_RESET, false), (PHY_RESET, true)]);
        assert!(clock.now.get() >= PHY_RESET_HOLD_NS + PHY_RESET_WAIT_NS);
        assert_eq!(g.phy_id, 0x001c_c916);
        let gw: Vec<u32> = grf.writes().into_iter().map(|w| w.1).collect();
        assert_eq!(gw, vec![0x0e00_0800, 0x0040_0040, 0x0030_0030, 0xffff_161e], "RMII, 100M clock, delay values");
        assert_eq!((b.regs.get(reg::ADDR0_HIGH), b.regs.get(reg::ADDR0_LOW)), (0x8000_5634, 0x125e_0002));
        assert_eq!(b.regs.get(reg::MAC_FRAME_FILTER), bits::FILTER_PM, "every group, no other machine's unicast");
        assert_eq!((b.regs.get(reg::DMA_TX_BASE), b.regs.get(reg::DMA_RX_BASE)), (0x1000_0000, 0x1000_0040));
        assert_eq!(b.phy.borrow()[mii::ANAR as usize], mii::ADV_ALL);
        assert_eq!(b.phy.borrow()[mii::BMCR as usize], mii::BMCR_ANENABLE | mii::BMCR_ANRESTART);
        assert_eq!(b.mem.r32(LAYOUT.rx_desc(3) + 4), BUF_LEN as u32 | desc::RX_RER, "RX ring end");
        assert_eq!(b.mem.r32(LAYOUT.tx_desc(3)), desc::TX_TER, "TX ring end");

        assert_eq!(g.send(&[0; 60]), Err(GmacError::LinkDown));
        assert_eq!(g.poll_link(&clock), Ok(None), "still down");
        up(&b, mii::ADV_100FULL | mii::ADV_CSMA);
        assert_eq!(g.poll_link(&clock), Ok(Some(Link { up: true, speed_100: true, full_duplex: true })));
        assert_eq!(b.regs.get(reg::MAC_CONFIG), bits::CFG_PS | bits::CFG_ACS | bits::CFG_FES | bits::CFG_DM | bits::CFG_TE | bits::CFG_RE);
        assert_eq!(b.regs.get(reg::DMA_OP_MODE) & (bits::OP_ST | bits::OP_SR), bits::OP_ST | bits::OP_SR);

        // Six frames through a four-entry ring: the engine drains each at once.
        for n in 0..6u8 {
            let f: Vec<u8> = (0..64).map(|i| i ^ n).collect();
            g.send(&f).unwrap();
        }
        assert_eq!(b.sent.borrow().len(), 6);
        assert_eq!(b.sent.borrow()[5][1], 1 ^ 5);
        assert_eq!(g.take_irq() & bits::ST_TI, bits::ST_TI);
        assert_eq!(g.take_irq(), 0, "acknowledged");
        assert_eq!(g.send(&[0; 1600]), Err(GmacError::FrameTooLong));

        let mut buf = [0u8; 1514];
        assert_eq!(g.recv(&mut buf), None);
        inject(&b.mem, 0, &[0xaa; 100]);
        inject(&b.mem, 1, &[0xbb; 42]);
        assert_eq!(g.recv(&mut buf), Some(Ok(100)));
        assert_eq!(buf[99], 0xaa);
        assert_eq!(g.recv(&mut [0u8; 10]), Some(Err(RxError::TooSmall { len: 42 })));
        b.mem.w32(LAYOUT.rx_desc(2), 64 << 16 | desc::RX_FS | desc::RX_LS | desc::RX_ES);
        assert!(matches!(g.recv(&mut buf), Some(Err(RxError::Bad { .. }))));
        assert_eq!(b.mem.r32(LAYOUT.rx_desc(0)), desc::OWN, "descriptors go back to the DMA");
    }

    #[test]
    fn send_ring_full_without_a_dma_and_init_errors() {
        // A MAC whose TX DMA never runs: the ring fills up after four frames.
        let b = board();
        b.regs.on_write(|r, off, v| {
            match off {
                reg::DMA_BUS_MODE => r.set(off, v & !bits::BUS_SWR),
                reg::MII_ADDR => {
                    let rd = ((v >> 6) & 0x1f) as u8;
                    let val = match rd {
                        mii::PHYID1 => 0x22,
                        mii::PHYID2 => 0x1555,
                        mii::BMSR => mii::BMSR_LINK | mii::BMSR_ANEGCOMPLETE,
                        mii::ANLPAR | mii::ANAR => mii::ADV_10HALF,
                        _ => 0,
                    };
                    r.set(reg::MII_DATA, u32::from(val));
                    r.set(off, v & !bits::MII_BUSY);
                }
                _ => return false,
            }
            true
        });
        let grf = RegSim::new();
        let mut g = gmac(&b, &grf);
        let clock = FakeClock::default();
        g.init(&mut Gpio(Vec::new()), &clock).unwrap();
        assert_eq!(g.poll_link(&clock).unwrap(), Some(Link { up: true, speed_100: false, full_duplex: false }), "10 Mbit/s half duplex");
        assert_eq!(grf.writes().last().map(|w| w.1), Some(0x0030_0000), "GRF back to 10 Mbit/s");
        for _ in 0..4 {
            g.send(&[1; 60]).unwrap();
        }
        assert_eq!(g.send(&[1; 60]), Err(GmacError::TxFull));

        // No reference clock: the DMA reset never ends. No PHY: all ones.
        let dead = RegSim::new();
        dead.set(reg::DMA_BUS_MODE, 1);
        dead.on_write(|_, off, _| off == reg::DMA_BUS_MODE);
        let mem = MemDma::new(0, LAYOUT.bytes());
        let cfg = GmacConfig { mac: MAC, csr_hz: 100_000_000, layout: LAYOUT, promiscuous: true };
        assert_eq!(Gmac::new(dead, RegSim::new(), mem.clone(), cfg).init(&mut Gpio(Vec::new()), &clock), Err(GmacError::ResetTimeout));
        let nophy = RegSim::new();
        nophy.on_write(|r, off, v| {
            if off == reg::DMA_BUS_MODE {
                r.set(off, v & !bits::BUS_SWR);
                return true;
            }
            if off == reg::MII_ADDR {
                r.set(reg::MII_DATA, 0xffff);
                r.set(off, v & !1);
                return true;
            }
            false
        });
        assert_eq!(Gmac::new(nophy.clone(), RegSim::new(), mem.clone(), cfg).init(&mut Gpio(Vec::new()), &clock), Err(GmacError::NoPhy));
        assert_eq!(nophy.get(reg::MAC_FRAME_FILTER), bits::FILTER_PR, "promiscuous");
        assert_eq!(Gmac::new(RegSim::new(), RegSim::new(), MemDma::new(0, 64), cfg).init(&mut Gpio(Vec::new()), &clock), Err(GmacError::BadDmaBuffer));
    }
}
