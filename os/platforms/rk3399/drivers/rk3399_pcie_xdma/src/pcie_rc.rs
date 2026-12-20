//! RK3399 PCIe root complex: PHY, resets, PERST#, link training, address translation, the
//! enumeration of the one endpoint behind it (the DHO900 FPGA's XDMA, `10ee:7022`) and teardown.
//!
//! Register blocks (RK3399 TRM, PCIe chapter):
//! - APB `0xfd00_0000`: client registers at `0x0`, root port config space at `0x80_0000`, core
//!   management at `0x90_0000`, AXI address translation at `0xc0_0000`.
//! - AXI `0xf800_0000`: outbound region 0 is the 32 MiB configuration window; regions 1.. are
//!   1 MiB memory windows starting at `0xfa00_0000` (30 of them, up to `0xfbe0_0000`).
//! - GRF `0xff77_0000`: the PCIe PHY's configuration port (`0xe220`), lane power (`0xe214`) and
//!   status (`0xe2a4`).
//!
//! CRU soft resets and the PERST# line (GPIO2_C2) belong to the SoC layer; this driver asks for
//! them through [`PcieBoard`].
//!
//! The FPGA endpoint exists only after it booted its image (over SPI1), and reconfiguring it
//! while the link is up can lock the CPU bus. [`PcieRc::teardown`] therefore stops the endpoint's
//! decoding, drops the BARs, holds PERST# and resets the controller; after an FPGA reboot
//! [`PcieRc::bring_up`] runs the whole sequence again.

use crate::mmio::{hiword, poll};
use makepad_os_core::drv::{Clock, Mmio};

pub const APB_BASE: u64 = 0xfd00_0000;
pub const AXI_BASE: u64 = 0xf800_0000;
pub const AXI_CFG_LEN: u64 = 32 << 20;
pub const MEM_BASE: u64 = 0xfa00_0000;
pub const MEM_LEN: u64 = 0x01e0_0000;
pub const GRF_BASE: u64 = 0xff77_0000;

pub const XDMA_VENDOR: u16 = 0x10ee;
pub const XDMA_DEVICE: u16 = 0x7022;

/// Client registers (APB + 0).
pub mod client {
    pub const CONFIG: u32 = 0x00;
    pub const DEBUG_OUT_0: u32 = 0x3c;
    pub const BASIC_STATUS1: u32 = 0x48;
    pub const INT_MASK: u32 = 0x4c;
    pub const INT_STATUS: u32 = 0x50;

    pub const CONF_ENABLE: u32 = 1 << 0;
    pub const LINK_TRAIN_ENABLE: u32 = 1 << 1;
    pub const ARI_ENABLE: u32 = 1 << 3;
    pub const LANE_NUM_MASK: u32 = 0x30;
    pub const MODE_SELECT_RC: u32 = 1 << 6;
    pub const GEN_SEL_2: u32 = 1 << 7;

    /// BASIC_STATUS1[21:20]: both bits set = data link up.
    pub const LINK_STATUS_MASK: u32 = 3 << 20;
    pub const LINK_STATUS_UP: u32 = 3 << 20;
    pub const LTSSM_MASK: u32 = 0x3f;
    pub const LTSSM_L0: u32 = 0x10;
}

/// Core management registers (APB + 0x90_0000).
pub mod core_mgmt {
    pub const CTRL: u32 = 0x90_0000;
    pub const CTRL_PLC1: u32 = 0x90_0004;
    pub const CONFIG_VENDOR: u32 = 0x90_0044;
    pub const INT_MASK: u32 = 0x90_0210;
    pub const RC_BAR_CONF: u32 = 0x90_0300;

    pub const PL_CONF_SPEED_MASK: u32 = 0x18;
    pub const PL_CONF_SPEED_5G: u32 = 0x08;
    pub const PL_CONF_LANE_MASK: u32 = 0x06;
    pub const PL_CONF_LANE_SHIFT: u32 = 1;
    pub const PLC1_FTS_MASK: u32 = 0x00ff_ff00;
    pub const PLC1_FTS_SHIFT: u32 = 8;
    pub const PLC1_FTS_CNT: u32 = 0xffff;
    pub const ROCKCHIP_VENDOR_ID: u32 = 0x1d87;
}

/// The root port's own configuration space (APB + 0x80_0000).
pub mod rc_cfg {
    pub const BASE: u32 = 0x80_0000;
    pub const RID_CCR: u32 = BASE + 0x08;
    pub const LINK_CAP: u32 = BASE + 0xcc;
    pub const LCS: u32 = BASE + 0xd0;
    pub const LINK_CAP_L0S: u32 = 1 << 10;
    pub const LCS_RETRAIN: u32 = 1 << 5;
    /// PCI-to-PCI bridge, class 0x060400, in RID_CCR[31:8].
    pub const CLASS_BRIDGE: u32 = 0x0604_0000;
}

/// AXI address translation (APB + 0xc0_0000).
pub mod atu {
    pub const OB_BASE: u32 = 0xc0_0000;
    pub const OB_STRIDE: u32 = 0x20;
    pub const OB_ADDR0: u32 = 0x0;
    pub const OB_ADDR1: u32 = 0x4;
    pub const OB_DESC0: u32 = 0x8;
    pub const OB_DESC1: u32 = 0xc;
    pub const IB_BASE: u32 = 0xc0_0800;
    pub const IB_STRIDE: u32 = 0x8;

    pub const ADDR0_NUM_BITS: u32 = 0x3f;
    pub const ADDR0_LO_ADDR: u32 = 0xffff_ff00;
    pub const DESC0_TYPE_MASK: u32 = 0xf;
    pub const DESC0_FIXED: u32 = 1 << 23;
    pub const TYPE_MEM: u32 = 0x2;
    pub const TYPE0_CFG: u32 = 0xa;
    pub const TYPE1_CFG: u32 = 0xb;
    /// Region 0 passes 25 address bits (32 MiB: bus, device, function, register).
    pub const REGION0_PASS_BITS: u32 = 25 - 1;
    /// MEM regions are 1 MiB each.
    pub const MEM_REGION_PASS_BITS: u32 = 20 - 1;
    pub const MEM_REGION_SIZE: u64 = 1 << 20;
    /// Inbound region 2 (BAR2 of the root port) passes 32 bits: the whole low 4 GiB of RAM.
    pub const IB_RAM_REGION: u32 = 2;
    pub const IB_RAM_PASS_BITS: u32 = 32 - 1;
}

/// The PCIe PHY behind the GRF.
pub mod grf {
    pub const PCIE_LANEOFF: u32 = 0xe214;
    pub const PCIE_CONF: u32 = 0xe220;
    pub const PCIE_STATUS: u32 = 0xe2a4;

    pub const PLL_LOCKED: u32 = 1 << 9;
    pub const PLL_OUTPUT: u32 = 1 << 10;

    pub const CFG_DATA_SHIFT: u32 = 7;
    pub const CFG_DATA_MASK: u32 = 0xf;
    pub const CFG_ADDR_SHIFT: u32 = 1;
    pub const CFG_ADDR_MASK: u32 = 0x3f;
    pub const CFG_WR_ENABLE: u32 = 1;

    pub const CFG_PLL_LOCK: u32 = 0x10;
    pub const CFG_CLK_TEST: u32 = 0x10;
    pub const CFG_CLK_SCC: u32 = 0x12;
    pub const CFG_SEPE_RATE: u32 = 1 << 3;
    pub const CFG_PLL_100M: u32 = 1 << 3;
    pub const LANE_IDLE_A_SHIFT: u32 = 3;
    pub const LANES: u32 = 4;
}

/// Standard config space offsets used here.
mod pci {
    pub const VENDOR_DEVICE: u32 = 0x00;
    pub const COMMAND: u32 = 0x04;
    pub const BAR0: u32 = 0x10;
    pub const BRIDGE_BUSES: u32 = 0x18;
    pub const BRIDGE_MEM: u32 = 0x20;
    pub const CMD_MEM: u32 = 1 << 1;
    pub const CMD_MASTER: u32 = 1 << 2;
}

/// CRU soft resets of the PCIe block (the SoC layer maps them to CRU_SOFTRST_CON bits).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcieResets(pub u16);

impl PcieResets {
    pub const CORE: Self = Self(1 << 0);
    pub const MGMT: Self = Self(1 << 1);
    pub const MGMT_STICKY: Self = Self(1 << 2);
    pub const PIPE: Self = Self(1 << 3);
    pub const PM: Self = Self(1 << 4);
    pub const PCLK: Self = Self(1 << 5);
    pub const ACLK: Self = Self(1 << 6);
    pub const PHY: Self = Self(1 << 7);
    pub const ALL: Self = Self(0xff);

    pub const fn or(self, o: Self) -> Self {
        Self(self.0 | o.0)
    }
    pub const fn contains(self, o: Self) -> bool {
        self.0 & o.0 == o.0
    }
}

/// What the root complex needs from the board and the SoC layer.
pub trait PcieBoard {
    /// PERST# to the endpoint (GPIO2_C2): `true` holds the endpoint in reset.
    fn set_perst(&mut self, asserted: bool);
    /// Asserts or releases the given CRU soft resets.
    fn set_resets(&mut self, which: PcieResets, asserted: bool);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcieError {
    PhyPllTimeout,
    PhyOutputTimeout,
    /// No link within the training window; `ltssm` is the last LTSSM state seen.
    LinkTimeout { ltssm: u32 },
    NotUp,
    NoEndpoint,
    WrongDevice { vendor: u16, device: u16 },
    /// The endpoint's BARs do not fit the 30 MiB memory window.
    BarWindowFull,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkInfo {
    /// 1 = 2.5 GT/s, 2 = 5.0 GT/s.
    pub gen: u8,
    pub lanes: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EndpointBars {
    pub vendor: u16,
    pub device: u16,
    /// XDMA DMA control registers (64 KiB on the DHO900).
    pub bar0: u64,
    pub bar0_len: u64,
    /// FPGA register window (the XDMA bypass BAR, 32 KiB on the DHO900).
    pub bar1: u64,
    pub bar1_len: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Down,
    Up(LinkInfo),
}

/// Timing of the bring-up. The defaults are what the RK3399 needs; tests shorten nothing (they
/// run on virtual time).
#[derive(Clone, Copy, Debug)]
pub struct PcieTiming {
    pub reset_settle_ns: u64,
    pub phy_lock_timeout_ns: u64,
    /// Reference clock running before PERST# is released (PCIe CEM T_PVPERL: 100 ms).
    pub perst_hold_ns: u64,
    pub link_timeout_ns: u64,
    pub poll_ns: u64,
}

impl Default for PcieTiming {
    fn default() -> Self {
        Self { reset_settle_ns: 10_000, phy_lock_timeout_ns: 1_000_000_000, perst_hold_ns: 100_000_000, link_timeout_ns: 500_000_000, poll_ns: 20_000 }
    }
}

/// The root complex. `apb`, `axi` and `grf` are the three mapped register blocks (see the module
/// doc); `axi` covers at least the 32 MiB configuration window.
pub struct PcieRc<A: Mmio, X: Mmio, G: Mmio, B: PcieBoard, C: Clock> {
    pub apb: A,
    pub axi: X,
    pub grf: G,
    pub board: B,
    pub clock: C,
    pub timing: PcieTiming,
    /// Lanes the controller is configured for (the PHY has 4; the FPGA trains 2).
    pub lanes: u8,
    state: State,
    bars: Option<EndpointBars>,
    /// The controller's bus clocks are out of reset, so its APB registers and the ECAM window
    /// answer. An access while ACLK/PCLK are held in reset gets no response and stalls the bus.
    regs_live: bool,
}

const LINK_LANES_DEFAULT: u8 = 4;

impl<A: Mmio, X: Mmio, G: Mmio, B: PcieBoard, C: Clock> PcieRc<A, X, G, B, C> {
    pub fn new(apb: A, axi: X, grf: G, board: B, clock: C) -> Self {
        Self { apb, axi, grf, board, clock, timing: PcieTiming::default(), lanes: LINK_LANES_DEFAULT, state: State::Down, bars: None, regs_live: false }
    }

    pub fn link(&self) -> Option<LinkInfo> {
        match self.state {
            State::Up(l) => Some(l),
            State::Down => None,
        }
    }

    pub fn bars(&self) -> Option<EndpointBars> {
        self.bars
    }

    fn phy_cfg_write(&self, addr: u32, data: u32) {
        use grf::*;
        self.grf.w32(PCIE_CONF, hiword(CFG_DATA_MASK << CFG_DATA_SHIFT, data << CFG_DATA_SHIFT) | hiword(CFG_ADDR_MASK << CFG_ADDR_SHIFT, addr << CFG_ADDR_SHIFT));
        self.clock.wait(1_000);
        self.grf.w32(PCIE_CONF, hiword(CFG_WR_ENABLE, CFG_WR_ENABLE));
        self.clock.wait(1_000);
        self.grf.w32(PCIE_CONF, hiword(CFG_WR_ENABLE, 0));
    }

    fn phy_lanes(&self, on: bool) {
        for lane in 0..grf::LANES {
            let bit = 1 << (grf::LANE_IDLE_A_SHIFT + lane);
            self.grf.w32(grf::PCIE_LANEOFF, hiword(bit, if on { 0 } else { bit }));
        }
    }

    fn phy_select_pll_lock(&self) {
        use grf::*;
        self.grf.w32(PCIE_CONF, hiword(CFG_ADDR_MASK << CFG_ADDR_SHIFT, CFG_PLL_LOCK << CFG_ADDR_SHIFT));
    }

    fn phy_power_on(&mut self) -> Result<(), PcieError> {
        let t = self.timing;
        self.phy_lanes(true);
        self.board.set_resets(PcieResets::PHY, false);
        self.phy_select_pll_lock();
        let grf = &self.grf;
        if !poll(&self.clock, t.phy_lock_timeout_ns, t.poll_ns, || grf.r32(grf::PCIE_STATUS) & grf::PLL_LOCKED != 0) {
            return Err(PcieError::PhyPllTimeout);
        }
        // 100 MHz reference, separate refclk rate select (the board's PHY clock is 100 MHz).
        self.phy_cfg_write(grf::CFG_CLK_TEST, grf::CFG_SEPE_RATE);
        self.phy_cfg_write(grf::CFG_CLK_SCC, grf::CFG_PLL_100M);
        let grf = &self.grf;
        if !poll(&self.clock, t.phy_lock_timeout_ns, t.poll_ns, || grf.r32(grf::PCIE_STATUS) & grf::PLL_OUTPUT == 0) {
            return Err(PcieError::PhyOutputTimeout);
        }
        self.phy_select_pll_lock();
        let grf = &self.grf;
        if !poll(&self.clock, t.phy_lock_timeout_ns, t.poll_ns, || grf.r32(grf::PCIE_STATUS) & grf::PLL_LOCKED != 0) {
            return Err(PcieError::PhyPllTimeout);
        }
        Ok(())
    }

    fn link_up_now(&self) -> bool {
        self.regs_live && self.apb.r32(client::BASIC_STATUS1) & client::LINK_STATUS_MASK == client::LINK_STATUS_UP
    }

    /// True while the controller's registers may be accessed (bus clocks out of reset).
    pub fn regs_live(&self) -> bool {
        self.regs_live
    }

    /// Brings the controller from reset to a trained link and programs the address translation.
    /// Safe to call again after [`teardown`](Self::teardown) (FPGA reboot) or a failed attempt.
    pub fn bring_up(&mut self) -> Result<LinkInfo, PcieError> {
        self.state = State::Down;
        self.bars = None;
        let t = self.timing;

        // 1. Endpoint and controller in reset.
        self.board.set_perst(true);
        self.regs_live = false;
        self.board.set_resets(PcieResets::ALL, true);
        self.clock.wait(t.reset_settle_ns);

        // 2. Bus clocks and power management out of reset first.
        self.board.set_resets(PcieResets::PM.or(PcieResets::ACLK).or(PcieResets::PCLK), false);
        self.clock.wait(t.reset_settle_ns);
        self.regs_live = true;

        // 3. Client configuration: Gen2, root complex, lane count, training held off for now.
        self.apb.w32(client::CONFIG, hiword(client::GEN_SEL_2, client::GEN_SEL_2));
        let lane_code = (self.lanes.max(1).trailing_zeros() & 3) << 4;
        self.apb.w32(
            client::CONFIG,
            hiword(client::LINK_TRAIN_ENABLE, 0)
                | hiword(client::ARI_ENABLE, client::ARI_ENABLE)
                | hiword(client::LANE_NUM_MASK, lane_code)
                | hiword(client::CONF_ENABLE, client::CONF_ENABLE)
                | hiword(client::MODE_SELECT_RC, client::MODE_SELECT_RC),
        );

        // 4. PHY power-up and PLL lock.
        self.phy_power_on()?;

        // 5. Core out of reset.
        self.board.set_resets(PcieResets::MGMT_STICKY.or(PcieResets::CORE).or(PcieResets::MGMT).or(PcieResets::PIPE), false);
        self.clock.wait(t.reset_settle_ns);

        // 6. Root port identity and link capabilities.
        let plc1 = self.apb.r32(core_mgmt::CTRL_PLC1);
        self.apb.w32(core_mgmt::CTRL_PLC1, (plc1 & !core_mgmt::PLC1_FTS_MASK) | (core_mgmt::PLC1_FTS_CNT << core_mgmt::PLC1_FTS_SHIFT));
        self.apb.w32(core_mgmt::CONFIG_VENDOR, core_mgmt::ROCKCHIP_VENDOR_ID);
        self.apb.w32(rc_cfg::RID_CCR, rc_cfg::CLASS_BRIDGE);
        let cap = self.apb.r32(rc_cfg::LINK_CAP);
        self.apb.w32(rc_cfg::LINK_CAP, cap & !rc_cfg::LINK_CAP_L0S);
        self.apb.w32(client::INT_MASK, 0xffff_ffff);
        self.apb.w32(core_mgmt::INT_MASK, 0xffff_ffff);

        // 7. Reference clock runs; release PERST# and train (Gen1 first, then retrain to Gen2).
        self.clock.wait(t.perst_hold_ns);
        self.apb.w32(client::CONFIG, hiword(client::LINK_TRAIN_ENABLE, client::LINK_TRAIN_ENABLE));
        self.board.set_perst(false);
        let apb = &self.apb;
        if !poll(&self.clock, t.link_timeout_ns, t.poll_ns, || apb.r32(client::BASIC_STATUS1) & client::LINK_STATUS_MASK == client::LINK_STATUS_UP) {
            let ltssm = self.apb.r32(client::DEBUG_OUT_0) & client::LTSSM_MASK;
            self.board.set_perst(true);
            return Err(PcieError::LinkTimeout { ltssm });
        }
        let lcs = self.apb.r32(rc_cfg::LCS);
        self.apb.w32(rc_cfg::LCS, lcs | rc_cfg::LCS_RETRAIN);
        let apb = &self.apb;
        let gen2 = poll(&self.clock, t.link_timeout_ns, t.poll_ns, || apb.r32(core_mgmt::CTRL) & core_mgmt::PL_CONF_SPEED_MASK == core_mgmt::PL_CONF_SPEED_5G);
        let ctrl = self.apb.r32(core_mgmt::CTRL);
        let lanes = 1u8 << ((ctrl & core_mgmt::PL_CONF_LANE_MASK) >> core_mgmt::PL_CONF_LANE_SHIFT);

        // 8. Address translation.
        self.program_atu();

        let info = LinkInfo { gen: if gen2 { 2 } else { 1 }, lanes };
        self.state = State::Up(info);
        Ok(info)
    }

    fn ob_region(&self, region: u32, kind: u32, pass_bits: u32, pci_addr: u64) {
        let base = atu::OB_BASE + region * atu::OB_STRIDE;
        self.apb.w32(base + atu::OB_ADDR0, (pass_bits & atu::ADDR0_NUM_BITS) | (pci_addr as u32 & atu::ADDR0_LO_ADDR));
        self.apb.w32(base + atu::OB_ADDR1, (pci_addr >> 32) as u32);
        self.apb.w32(base + atu::OB_DESC0, atu::DESC0_FIXED | kind);
        self.apb.w32(base + atu::OB_DESC1, 0);
    }

    fn program_atu(&self) {
        self.apb.w32(core_mgmt::RC_BAR_CONF, 0);
        // Region 0: type 0 configuration requests to the bus right below the root port.
        self.ob_region(0, atu::TYPE0_CFG, atu::REGION0_PASS_BITS, 0);
        // Regions 1..=30: the memory window, identity-mapped (CPU address = PCI address).
        let regions = (MEM_LEN / atu::MEM_REGION_SIZE) as u32;
        for i in 0..regions {
            self.ob_region(i + 1, atu::TYPE_MEM, atu::MEM_REGION_PASS_BITS, MEM_BASE + u64::from(i) * atu::MEM_REGION_SIZE);
        }
        // Inbound: the endpoint's DMA reaches the low 4 GiB of RAM untranslated.
        let ib = atu::IB_BASE + atu::IB_RAM_REGION * atu::IB_STRIDE;
        self.apb.w32(ib, atu::IB_RAM_PASS_BITS);
        self.apb.w32(ib + 4, 0);
    }

    /// Configuration read: bus 0 is the root port (device 0 only), bus 1 the endpoint.
    pub fn cfg_read32(&self, bus: u8, dev: u8, func: u8, reg: u32) -> Option<u32> {
        if !self.regs_live {
            return None;
        }
        match (bus, dev, func) {
            (0, 0, 0) => Some(self.apb.r32(rc_cfg::BASE + (reg & 0xffc))),
            (1, _, _) if self.link().is_some() => Some(self.axi.r32(ecam_offset(bus, dev, func, reg))),
            _ => None,
        }
    }

    pub fn cfg_write32(&self, bus: u8, dev: u8, func: u8, reg: u32, v: u32) -> bool {
        if !self.regs_live {
            return false;
        }
        match (bus, dev, func) {
            (0, 0, 0) => {
                self.apb.w32(rc_cfg::BASE + (reg & 0xffc), v);
                true
            }
            (1, _, _) if self.link().is_some() => {
                self.axi.w32(ecam_offset(bus, dev, func, reg), v);
                true
            }
            _ => false,
        }
    }

    /// Enumerates `0000:01:00.0`, checks it is the XDMA endpoint, assigns its BARs inside the
    /// memory window and enables memory decoding and bus mastering (command = 0x0006).
    pub fn probe_endpoint(&mut self) -> Result<EndpointBars, PcieError> {
        if self.link().is_none() {
            return Err(PcieError::NotUp);
        }
        // Root port as a bridge: bus 0 -> 1..1, memory window = the outbound MEM window.
        self.cfg_write32(0, 0, 0, pci::BRIDGE_BUSES, 0x0001_0100);
        let limit = MEM_BASE + MEM_LEN - 1;
        self.cfg_write32(0, 0, 0, pci::BRIDGE_MEM, ((MEM_BASE >> 16) as u32 & 0xfff0) | (limit as u32 & 0xfff0_0000));
        self.cfg_write32(0, 0, 0, pci::COMMAND, pci::CMD_MEM | pci::CMD_MASTER);

        let id = self.cfg_read32(1, 0, 0, pci::VENDOR_DEVICE).unwrap_or(0xffff_ffff);
        if id == 0xffff_ffff || id == 0 {
            return Err(PcieError::NoEndpoint);
        }
        let (vendor, device) = (id as u16, (id >> 16) as u16);
        if (vendor, device) != (XDMA_VENDOR, XDMA_DEVICE) {
            return Err(PcieError::WrongDevice { vendor, device });
        }

        // Decoding off while the BARs are sized.
        self.cfg_write32(1, 0, 0, pci::COMMAND, 0);
        let mut next = MEM_BASE;
        let mut assigned = [(0u64, 0u64); 6];
        let mut i = 0;
        while i < 6 {
            let off = pci::BAR0 + 4 * i as u32;
            let orig = self.cfg_read32(1, 0, 0, off).unwrap_or(0);
            self.cfg_write32(1, 0, 0, off, 0xffff_ffff);
            let probe = self.cfg_read32(1, 0, 0, off).unwrap_or(0);
            self.cfg_write32(1, 0, 0, off, orig);
            let is_io = probe & 1 != 0;
            let is_64 = !is_io && (probe >> 1) & 3 == 2;
            let mask = probe & !0xf;
            if probe == 0 || is_io || mask == 0 {
                i += 1;
                continue;
            }
            let size = u64::from(!mask) + 1;
            let base = (next + size - 1) & !(size - 1);
            if base + size > MEM_BASE + MEM_LEN {
                return Err(PcieError::BarWindowFull);
            }
            self.cfg_write32(1, 0, 0, off, base as u32);
            if is_64 {
                self.cfg_write32(1, 0, 0, off + 4, 0);
            }
            assigned[i] = (base, size);
            next = base + size;
            i += if is_64 { 2 } else { 1 };
        }
        let cmd = self.cfg_read32(1, 0, 0, pci::COMMAND).unwrap_or(0);
        self.cfg_write32(1, 0, 0, pci::COMMAND, (cmd & !0x7) | pci::CMD_MEM | pci::CMD_MASTER);

        let bars = EndpointBars { vendor, device, bar0: assigned[0].0, bar0_len: assigned[0].1, bar1: assigned[1].0, bar1_len: assigned[1].1 };
        self.bars = Some(bars);
        Ok(bars)
    }

    /// Quiets the link before the FPGA is rebooted: endpoint decoding and bus mastering off, BARs
    /// forgotten (the caller must have dropped its BAR mappings), PERST# held, controller and PHY
    /// in reset. Idempotent: a controller already held in reset (or never brought up) is not
    /// touched over APB again.
    pub fn teardown(&mut self) {
        if self.bars.take().is_some() {
            self.cfg_write32(1, 0, 0, pci::COMMAND, 0);
        }
        self.state = State::Down;
        if self.regs_live {
            self.apb.w32(client::CONFIG, hiword(client::LINK_TRAIN_ENABLE, 0));
        }
        self.board.set_perst(true);
        self.regs_live = false;
        self.board.set_resets(PcieResets::ALL, true);
        self.phy_lanes(false);
    }

    /// True if the data link reports up right now (cheap; one register read).
    pub fn link_alive(&self) -> bool {
        self.link().is_some() && self.link_up_now()
    }
}

/// Offset of a configuration register inside region 0 (standard ECAM layout).
pub const fn ecam_offset(bus: u8, dev: u8, func: u8, reg: u32) -> u32 {
    ((bus as u32) << 20) | (((dev as u32) & 0x1f) << 15) | (((func as u32) & 7) << 12) | (reg & 0xffc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmio::apply_hiword;
    use crate::mmio::testclock::FakeClock;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;

    /// A model of the RK3399 PCIe controller with the DHO900 FPGA endpoint behind it.
    #[derive(Default)]
    struct Sim {
        perst_asserted: bool,
        resets: u16,
        client_cfg: u32,
        lane_off: u32,
        grf_conf: u32,
        apb: BTreeMap<u32, u32>,
        retrained: bool,
        ep_present: bool,
        ep_cfg: BTreeMap<u32, u32>,
        ep_bar_sizes: [u32; 6],
        bar_sizing: [bool; 6],
        perst_log: Vec<bool>,
        /// APB or ECAM accesses while ACLK/PCLK were held in reset: on silicon each one stalls the bus.
        stalled: u32,
    }

    impl Sim {
        fn new(ep: bool) -> Rc<RefCell<Sim>> {
            let mut s = Sim { ep_present: ep, resets: 0xff, perst_asserted: true, lane_off: 0xff, ..Default::default() };
            s.ep_cfg.insert(0, 0x7022_10ee);
            s.ep_bar_sizes = [64 << 10, 32 << 10, 0, 0, 0, 0];
            Rc::new(RefCell::new(s))
        }
        fn bus_in_reset(&self) -> bool {
            self.resets & (PcieResets::ACLK.0 | PcieResets::PCLK.0) != 0
        }
        fn pll_locked(&self) -> bool {
            self.resets & PcieResets::PHY.0 == 0 && self.lane_off & 0x78 == 0
        }
        fn link_up(&self) -> bool {
            let c = self.client_cfg;
            self.ep_present
                && !self.perst_asserted
                && self.resets == 0
                && self.pll_locked()
                && c & client::LINK_TRAIN_ENABLE != 0
                && c & client::CONF_ENABLE != 0
                && c & client::MODE_SELECT_RC != 0
        }
    }

    struct Apb(Rc<RefCell<Sim>>);
    struct Axi(Rc<RefCell<Sim>>);
    struct Grf(Rc<RefCell<Sim>>);
    struct Board(Rc<RefCell<Sim>>);

    impl PcieBoard for Board {
        fn set_perst(&mut self, asserted: bool) {
            let mut s = self.0.borrow_mut();
            s.perst_asserted = asserted;
            s.perst_log.push(asserted);
        }
        fn set_resets(&mut self, which: PcieResets, asserted: bool) {
            let mut s = self.0.borrow_mut();
            if asserted {
                s.resets |= which.0;
                s.retrained = false;
            } else {
                s.resets &= !which.0;
            }
        }
    }

    macro_rules! only32 {
        () => {
            fn r8(&self, _: u32) -> u8 {
                unreachable!()
            }
            fn r16(&self, _: u32) -> u16 {
                unreachable!()
            }
            fn w8(&self, _: u32, _: u8) {
                unreachable!()
            }
            fn w16(&self, _: u32, _: u16) {
                unreachable!()
            }
        };
    }

    impl Mmio for Apb {
        only32!();
        fn r32(&self, off: u32) -> u32 {
            if self.0.borrow().bus_in_reset() {
                self.0.borrow_mut().stalled += 1;
            }
            let s = self.0.borrow();
            match off {
                client::BASIC_STATUS1 => {
                    if s.link_up() {
                        client::LINK_STATUS_UP
                    } else {
                        0
                    }
                }
                client::DEBUG_OUT_0 => {
                    if s.link_up() {
                        client::LTSSM_L0
                    } else {
                        0x02
                    }
                }
                client::CONFIG => s.client_cfg,
                core_mgmt::CTRL => {
                    if s.link_up() {
                        (1 << core_mgmt::PL_CONF_LANE_SHIFT) | if s.retrained { core_mgmt::PL_CONF_SPEED_5G } else { 0 }
                    } else {
                        0
                    }
                }
                _ => *s.apb.get(&off).unwrap_or(&0),
            }
        }
        fn w32(&self, off: u32, v: u32) {
            let mut s = self.0.borrow_mut();
            if s.bus_in_reset() {
                s.stalled += 1;
            }
            match off {
                client::CONFIG => s.client_cfg = apply_hiword(s.client_cfg, v),
                rc_cfg::LCS => {
                    if v & rc_cfg::LCS_RETRAIN != 0 && s.link_up() {
                        s.retrained = true;
                    }
                    s.apb.insert(off, v & !rc_cfg::LCS_RETRAIN);
                }
                _ => {
                    s.apb.insert(off, v);
                }
            }
        }
    }

    impl Mmio for Grf {
        only32!();
        fn r32(&self, off: u32) -> u32 {
            let s = self.0.borrow();
            match off {
                grf::PCIE_STATUS => {
                    if s.pll_locked() {
                        grf::PLL_LOCKED
                    } else {
                        0
                    }
                }
                grf::PCIE_CONF => s.grf_conf,
                grf::PCIE_LANEOFF => s.lane_off,
                _ => 0,
            }
        }
        fn w32(&self, off: u32, v: u32) {
            let mut s = self.0.borrow_mut();
            match off {
                grf::PCIE_CONF => s.grf_conf = apply_hiword(s.grf_conf, v),
                grf::PCIE_LANEOFF => s.lane_off = apply_hiword(s.lane_off, v),
                _ => {}
            }
        }
    }

    impl Mmio for Axi {
        only32!();
        fn r32(&self, off: u32) -> u32 {
            let s = self.0.borrow();
            let desc0 = *s.apb.get(&(atu::OB_BASE + atu::OB_DESC0)).unwrap_or(&0);
            let (bus, dev, func, reg) = (off >> 20, (off >> 15) & 0x1f, (off >> 12) & 7, off & 0xffc);
            if !s.link_up() || desc0 & atu::DESC0_TYPE_MASK != atu::TYPE0_CFG || bus != 1 || dev != 0 || func != 0 {
                return 0xffff_ffff;
            }
            if (pci::BAR0..pci::BAR0 + 24).contains(&reg) {
                let i = ((reg - pci::BAR0) / 4) as usize;
                let size = s.ep_bar_sizes[i];
                if s.bar_sizing[i] {
                    return if size == 0 { 0 } else { !(size - 1) };
                }
            }
            *s.ep_cfg.get(&reg).unwrap_or(&0)
        }
        fn w32(&self, off: u32, v: u32) {
            let mut s = self.0.borrow_mut();
            if !s.link_up() {
                return;
            }
            let reg = off & 0xffc;
            if (pci::BAR0..pci::BAR0 + 24).contains(&reg) {
                let i = ((reg - pci::BAR0) / 4) as usize;
                s.bar_sizing[i] = v == 0xffff_ffff;
                if v == 0xffff_ffff {
                    return;
                }
                let size = s.ep_bar_sizes[i];
                let v = if size == 0 { 0 } else { v & !(size - 1) };
                s.ep_cfg.insert(reg, v);
                return;
            }
            if reg != 0 {
                s.ep_cfg.insert(reg, v);
            }
        }
    }

    type Rc3399 = PcieRc<Apb, Axi, Grf, Board, FakeClock>;

    fn make_rc(sim: &Rc<RefCell<Sim>>) -> Rc3399 {
        PcieRc::new(Apb(sim.clone()), Axi(sim.clone()), Grf(sim.clone()), Board(sim.clone()), FakeClock::default())
    }

    #[test]
    fn bring_up_trains_gen2_x2_and_programs_the_atu() {
        let sim = Sim::new(true);
        let mut rc = make_rc(&sim);
        let link = rc.bring_up().expect("link");
        assert_eq!(link, LinkInfo { gen: 2, lanes: 2 }, "the FPGA trains Gen2 x2");
        let s = sim.borrow();
        assert!(!s.perst_asserted && s.resets == 0, "endpoint and controller out of reset");
        assert_eq!(s.perst_log.first(), Some(&true), "PERST# is asserted before anything else");
        let c = s.client_cfg;
        assert_eq!(c & (client::GEN_SEL_2 | client::CONF_ENABLE | client::MODE_SELECT_RC), client::GEN_SEL_2 | client::CONF_ENABLE | client::MODE_SELECT_RC, "Gen2 RC mode");
        assert_eq!(c & client::LANE_NUM_MASK, 2 << 4, "4-lane PHY configuration (log2 4 = 2)");
        let ob = |r: u32, f: u32| *s.apb.get(&(atu::OB_BASE + r * atu::OB_STRIDE + f)).unwrap();
        assert_eq!(ob(0, atu::OB_ADDR0), 24, "region 0 passes 25 bits");
        assert_eq!(ob(0, atu::OB_DESC0), 0x0080_000a, "region 0 is type 0 config");
        assert_eq!(ob(1, atu::OB_ADDR0), 0xfa00_0000 | 19, "region 1 = first MiB of MEM");
        assert_eq!(ob(1, atu::OB_DESC0), 0x0080_0002, "region 1 is MEM");
        assert_eq!(ob(30, atu::OB_ADDR0), 0xfbd0_0000 | 19, "region 30 = last MiB below 0xfbe0_0000");
        assert!(!s.apb.contains_key(&(atu::OB_BASE + 31 * atu::OB_STRIDE)), "no region past the window");
        assert_eq!(*s.apb.get(&(atu::IB_BASE + 2 * atu::IB_STRIDE)).unwrap(), 31, "inbound BAR2 passes 32 bits");
        assert_eq!(*s.apb.get(&rc_cfg::RID_CCR).unwrap(), 0x0604_0000, "root port is a PCI bridge");
    }

    #[test]
    fn probe_assigns_xdma_bars_and_teardown_allows_a_second_bring_up() {
        let sim = Sim::new(true);
        let mut rc = make_rc(&sim);
        assert_eq!(rc.probe_endpoint(), Err(PcieError::NotUp), "no probe before the link");
        rc.bring_up().unwrap();
        let bars = rc.probe_endpoint().expect("endpoint");
        assert_eq!((bars.vendor, bars.device), (0x10ee, 0x7022));
        assert_eq!((bars.bar0, bars.bar0_len), (0xfa00_0000, 64 << 10), "BAR0: XDMA control, 64 KiB");
        assert_eq!((bars.bar1, bars.bar1_len), (0xfa01_0000, 32 << 10), "BAR1: FPGA registers, 32 KiB");
        {
            let s = sim.borrow();
            assert_eq!(s.ep_cfg[&pci::COMMAND], 0x0006, "memory space + bus master");
            assert_eq!(s.ep_cfg[&pci::BAR0], 0xfa00_0000);
            assert_eq!(s.ep_cfg[&(pci::BAR0 + 4)], 0xfa01_0000);
            assert_eq!(s.apb[&(rc_cfg::BASE + pci::BRIDGE_BUSES)], 0x0001_0100, "bus 0 -> 1");
            assert_eq!(s.apb[&(rc_cfg::BASE + pci::BRIDGE_MEM)], 0xfbd0_fa00, "bridge window = MEM window");
        }

        rc.teardown();
        {
            let s = sim.borrow();
            assert!(s.perst_asserted, "PERST# held after teardown");
            assert_eq!(s.resets, 0xff, "controller and PHY in reset");
            assert_eq!(s.ep_cfg[&pci::COMMAND], 0, "endpoint decoding stopped before the link dropped");
            assert_eq!(s.lane_off & 0x78, 0x78, "PHY lanes idle");
        }
        assert!(rc.bars().is_none() && rc.link().is_none());
        assert_eq!(rc.cfg_read32(1, 0, 0, 0), None, "no config access while down");
        rc.teardown(); // idempotent

        // The FPGA reboots and comes back: the whole sequence works again.
        assert_eq!(rc.bring_up(), Ok(LinkInfo { gen: 2, lanes: 2 }));
        assert_eq!(rc.probe_endpoint().map(|b| b.bar1), Ok(0xfa01_0000));
        assert_eq!(sim.borrow().stalled, 0, "no register access while the bus clocks were in reset");
    }

    #[test]
    fn teardown_never_touches_a_controller_held_in_reset() {
        // After a true power-on the factory image is not up yet: bring-up fails, the probe tears
        // down, and the factory wait tears down again before its first attempt.
        let sim = Sim::new(false);
        let mut rc = make_rc(&sim);
        rc.teardown();
        assert_eq!(sim.borrow().stalled, 0, "a controller never brought up is only reset");
        assert!(rc.bring_up().is_err() && rc.regs_live(), "a failed link leaves the registers live");
        rc.teardown();
        rc.teardown();
        assert!(!rc.regs_live());
        assert!(!rc.link_alive() && rc.cfg_read32(0, 0, 0, 0).is_none() && !rc.cfg_write32(0, 0, 0, 0, 0));
        assert_eq!(sim.borrow().stalled, 0, "no APB access while ACLK/PCLK are held in reset");
        assert_eq!(sim.borrow().resets, 0xff);

        // The factory image comes up: the next attempt trains as usual.
        sim.borrow_mut().ep_present = true;
        assert_eq!(rc.bring_up(), Ok(LinkInfo { gen: 2, lanes: 2 }));
        assert_eq!(rc.probe_endpoint().map(|b| b.bar1), Ok(0xfa01_0000));
        assert_eq!(sim.borrow().stalled, 0);
    }

    #[test]
    fn missing_or_wrong_endpoint_is_reported() {
        let sim = Sim::new(false);
        let mut rc = make_rc(&sim);
        assert_eq!(rc.bring_up(), Err(PcieError::LinkTimeout { ltssm: 0x02 }), "no FPGA image: no link");
        assert!(sim.borrow().perst_asserted, "a failed attempt leaves PERST# held");

        let sim = Sim::new(true);
        sim.borrow_mut().ep_cfg.insert(0, 0x9038_10ee);
        let mut rc = make_rc(&sim);
        rc.bring_up().unwrap();
        assert_eq!(rc.probe_endpoint(), Err(PcieError::WrongDevice { vendor: 0x10ee, device: 0x9038 }));
    }

    #[test]
    fn ecam_layout() {
        assert_eq!(ecam_offset(1, 0, 0, 0x10), 0x0010_0010);
        assert_eq!(ecam_offset(1, 3, 2, 0x104), 0x0011_a104);
    }
}
