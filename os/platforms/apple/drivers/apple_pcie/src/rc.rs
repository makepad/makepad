//! The Apple PCIe root complex: bring-up, port training, enumeration, DMA binding and MSIs.
//!
//! Per port, bounded and non-fatal: a port whose link stays down is recorded as
//! [`PortState::NoLink`] and the others carry on. A port iBoot already trained (link up and the
//! port ready) keeps its PERST# and PHY set-up untouched.
//!
//! Enumeration gives each linked root port the next bus number, scans only device 0 on a
//! point-to-point link (other slots abort on the fabric), descends switches, sizes BARs and
//! places them 16 KiB-aligned in the outbound windows, then opens each bridge's windows on
//! 1 MiB boundaries around what lies behind it. Endpoints are left with memory decoding and bus
//! mastering off: [`ApplePcie::attach_dma`] binds the endpoint's requester id to a DART stream
//! (`PORT_RID2SID`, written and read back) and only then lets it master the bus.
//!
//! Pre-trained ports skip training waits. Cold training allows 50 ms for APPCLK, 110 ms for
//! Gen3 PERST#, and 200 ms for link-up. Gen4 allows 50 ms for LINKSTS_BUSY to clear and
//! uses the firmware's refclk-to-PERST and PERST-to-config intervals.
#![forbid(unsafe_code)]

use alloc::vec::Vec;
use apple_dart::mmio::poll;
use makepad_os_core::drv::{Clock, DmaAlloc, Mmio};
use makepad_os_core::hal::HalError;
use makepad_os_core::pci::{
    begin_power_on, describe, find_cap, finish_power_on, ConfigAccess, PciAddr, PciDeviceDesc, MSIX_CTRL_ENABLE, MSIX_CTRL_FUNCTION_MASK, MSIX_ENTRY_ADDR_HI, MSIX_ENTRY_LEN, MSIX_ENTRY_ADDR_LO, MSIX_ENTRY_CTRL_MASKED,
    MSIX_ENTRY_DATA, MSIX_ENTRY_VECTOR_CTRL, MSI_CTRL_64BIT, MSI_CTRL_ENABLE, PCI_BAR0, PCI_BAR_64BIT, PCI_BAR_IO, PCI_BAR_PREFETCH, PCI_BAR_UNASSIGNED, PCI_BRIDGE_BUSES, PCI_BRIDGE_MEM_WINDOW, PCI_BRIDGE_PREF_BASE_HI,
    PCI_BRIDGE_PREF_LIMIT_HI, PCI_BRIDGE_PREF_WINDOW, PCI_CAP_ID_EXP, PCI_CAP_ID_PM, PCI_CMD_BUS_MASTER, PCI_CMD_INTX_DISABLE, PCI_CMD_MEM_SPACE, PCI_COMMAND, PCI_FUNCTIONS, PCI_HEADER_KIND_BRIDGE, PCI_HEADER_KIND_MASK,
    PCI_HEADER_MULTI_FUNCTION, PCI_HEADER_TYPE, PCI_MAX_BARS, PCI_PM_D3_DELAY_US, PCI_VENDOR_ID,
};

use crate::dma::{ApplePciDmaAlloc, DartDomain, IovaPool};
use crate::ecam::{AppleEcam, OutboundAllocator, PcieRange};
use crate::gen4::{self, RcGen, Tunable32};
use crate::regs::{core_rc, pcie_cap, port, MAX_MSI_VECTORS, MAX_PORTS, MSI_DOORBELL_BUS_ADDR, MSI_GUARD_END, MSI_GUARD_START, PCI_CLASS_SERIAL, PCI_PROG_IF_XHCI, PCI_SUBCLASS_USB};

pub const RC_READY_TIMEOUT_NS: u64 = 50_000_000;
pub const APPCLK_READY_TIMEOUT_NS: u64 = 50_000_000;
/// PERST# held asserted after power and REFCLK are stable (PCIe CEM T_PVPERL).
pub const T_PVPERL_NS: u64 = 100_000_000;
pub const PERST_SETTLE_NS: u64 = 10_000_000;
pub const LINK_UP_TIMEOUT_NS: u64 = 200_000_000;
/// Before the first config request after link up (PCIe base spec, request retry status).
pub const T_RRS_NS: u64 = 100_000_000;
pub(crate) const POLL_STEP_NS: u64 = 100_000;
/// Bridges deeper than this are left closed: real topologies stop at 3, and it bounds the scan's
/// recursion on a kernel stack.
const MAX_BRIDGE_DEPTH: u32 = 16;
const PCI_IO_SPACE: u16 = 1 << 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortState {
    Disabled,
    NoLink,
    LinkUp { secondary_bus: u8, subordinate_bus: u8, pre_trained: bool },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ApplePciBar {
    pub pci_bus: u64,
    pub cpu_phys: u64,
    pub size: u64,
    pub flags: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApplePciEndpoint {
    pub port_index: u8,
    pub desc: PciDeviceDesc,
    pub bars: [ApplePciBar; PCI_MAX_BARS],
    pub rid: u16,
    pub pm_cap: u8,
    /// Factory MAC from ADT child node `local-mac-address`, if present.
    pub adt_mac: Option<[u8; 6]>,
}

/// Optional platform callbacks for PMGR clock gating and external PERST# GPIO.
pub trait PciePlatform {
    fn power_on_rc(&mut self) -> Result<(), HalError> {
        Ok(())
    }
    fn power_on_port(&mut self, _port: u8) -> Result<(), HalError> {
        Ok(())
    }
    fn init_gen4_phy(&mut self) -> Result<(), HalError> {
        Ok(())
    }
    fn port_config_tunables(&self, _port: u8) -> &[Tunable32] { &[] }
    fn appclk_auto_dis(&self, _port: u8) -> bool { false }
    fn discard_lane_read(&self, _port: u8) {}
    fn rc_tunables(&self, _port: u8) -> &[Tunable32] { &[] }
    fn rc_gen3_shadow_tunables(&self, _port: u8) -> &[Tunable32] { &[] }
    fn rc_gen4_shadow_tunables(&self, _port: u8) -> &[Tunable32] { &[] }
    fn expected_link_width(&self, _port: u8) -> u8 { 1 }
    fn enable_intr2axi(&mut self, _port: u8) {}
    fn clkreq_wait_ns(&self, _port: u8) -> u64 { 0 }
    fn t_refclk_to_perst_ns(&self, _port: u8) -> u64 { 100_000 }
    fn perst_to_config_ns(&self, _port: u8) -> u64 { 100_000_000 }
    fn on_linksts_busy_cleared(&mut self, _port: u8, _polls: u32, _linksts: u32, _root_id: u32, _exp_cap: u8) {}
    fn on_link_timeout(&mut self, _port: u8, _linksts: u32, _ltssmctl: u32, _intstat: u32, _appclk: u32, _status: u32, _perst_reg: u32, _rp_lnksts: u16, _rp_lnkctl2: u16) {}
    fn on_port_ready(&mut self, _port: u8) {}
    fn enable_port_refclk(&mut self, _port: u8) -> Result<(), HalError> {
        Ok(())
    }
    fn disable_port_refclk(&mut self, _port: u8) {}
    /// The port could not be put into reset or its application clock did not stop.
    fn on_quiesce_failed(&mut self, _port: u8) {}
    fn wait_clkreq(&mut self, _port: u8) -> Result<(), HalError> {
        Ok(())
    }
    fn max_link_speed(&self, _port: u8) -> u8 { 0 }
    fn apply_rp_tunables(&mut self, _port: u8, _cfg: &impl ConfigAccess) {}
    fn set_perst_gpio(&mut self, _port: u8, _asserted: bool) -> Result<(), HalError> {
        Ok(())
    }
    fn adt_mac_for_port(&self, _port: u8) -> Option<[u8; 6]> {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcieConfig {
    pub gen: RcGen,
    pub segment: u16,
    pub bus_start: u8,
    pub bus_end: u8,
    pub ecam_len: u64,
    pub msi_aic_die: u32,
    pub msi_aic_base: u32,
    pub msi_count: u16,    // 0 = polled fallback, typically 32
    pub msi_doorbell: u64, // default MSI_DOORBELL_BUS_ADDR (0xFFFF_F000)
}

impl Default for PcieConfig {
    fn default() -> Self {
        Self { gen: RcGen::Gen3, segment: 0, bus_start: 0, bus_end: 0xFF, ecam_len: 256 << 20, msi_aic_die: 0, msi_aic_base: 0, msi_count: MAX_MSI_VECTORS as u16, msi_doorbell: MSI_DOORBELL_BUS_ADDR }
    }
}

struct Port<M: Mmio> {
    index: u8,
    mmio: M,
    state: PortState,
    quiesced: bool,
    /// The requester id this driver put in each `RID2SID` slot.
    slots: [Option<u16>; port::RID2SID_MAX_ENTRIES],
    /// The Gen4 message vectors in use, one bit each.
    msi_vectors: u32,
}

/// What `attach_dma` / `enable_msi` set up for an endpoint, for `detach_endpoint`.
#[derive(Clone, Copy, Debug, Default)]
struct Binding {
    slot: Option<usize>,
    msi: Option<u16>,
    /// A vector of the endpoint's own port ([`ApplePcie::enable_gen4_msi`]).
    port_msi: Option<u8>,
}

/// A 256-bit set of bus numbers.
#[derive(Clone, Copy, Default)]
struct BusSet([u64; 4]);

impl BusSet {
    fn insert(&mut self, bus: u8) {
        self.0[usize::from(bus >> 6)] |= 1 << (bus & 63);
    }
    fn contains(&self, bus: u8) -> bool {
        self.0[usize::from(bus >> 6)] & 1 << (bus & 63) != 0
    }
    fn remove(&mut self, bus: u8) {
        self.0[usize::from(bus >> 6)] &= !(1 << (bus & 63));
    }
}

pub struct ApplePcie<M: Mmio, C: Clock> {
    cfg: PcieConfig,
    ecam: M,
    rc: M,
    ports: Vec<Port<M>>,
    clock: C,
    alloc: OutboundAllocator,
    endpoints: Vec<ApplePciEndpoint>,
    bindings: Vec<Binding>,
    msi_bitmap: u32,
    /// Buses enumeration numbered, and those of them on a point-to-point link (device 0 only).
    live: BusSet,
    p2p: BusSet,
}

impl<M: Mmio, C: Clock> ApplePcie<M, C> {
    /// Brings up root complex, trains (or preserves iBoot-trained) ports, assigns bus numbers
    /// and 16 KiB-aligned outbound BARs, and enumerates all endpoints. Strictly non-fatal per port.
    pub fn probe(cfg: PcieConfig, ecam: M, rc: M, ports: Vec<(u8, M)>, ranges: &[PcieRange], platform: &mut impl PciePlatform, clock: C) -> Result<Self, HalError> {
        // The doorbell must sit in the guard band `IovaPool` never hands out, dword aligned, and
        // below 4 GiB (`PORT_MSIADDR` is 32 bits wide).
        let doorbell_ok = (MSI_GUARD_START..MSI_GUARD_END).contains(&cfg.msi_doorbell) && cfg.msi_doorbell % 4 == 0;
        let msi_ok = cfg.msi_count == 0 || (cfg.msi_count.is_power_of_two() && usize::from(cfg.msi_count) <= MAX_MSI_VECTORS && doorbell_ok);
        if !msi_ok || ports.len() > MAX_PORTS || cfg.bus_start >= cfg.bus_end || ports.iter().any(|(i, _)| *i >= 32) {
            return Err(HalError::InvalidArg);
        }
        let mut ports: Vec<Port<M>> = ports.into_iter().map(|(index, mmio)| Port { index, mmio, state: PortState::Disabled, quiesced: false, slots: [None; port::RID2SID_MAX_ENTRIES], msi_vectors: 0 }).collect();
        ports.sort_by_key(|p| p.index);
        if ports.windows(2).any(|w| w[0].index == w[1].index) {
            return Err(HalError::InvalidArg);
        }
        platform.power_on_rc()?;
        if cfg.gen == RcGen::Gen4 {
            gen4::init_gen4_rc(&rc, platform, &clock)?;
        } else if rc.r32(core_rc::STAT) & core_rc::STAT_READY == 0 {
            rc.w32(core_rc::CTL, rc.r32(core_rc::CTL) | core_rc::CTL_RUN);
            poll(&clock, RC_READY_TIMEOUT_NS, POLL_STEP_NS, || rc.r32(core_rc::STAT) & core_rc::STAT_READY != 0)?;
        }
        let mut pcie = Self { cfg, ecam, rc, ports, clock, alloc: OutboundAllocator::new(ranges), endpoints: Vec::new(), bindings: Vec::new(), msi_bitmap: 0, live: BusSet::default(), p2p: BusSet::default() };
        for p in &mut pcie.ports {
            p.state = match cfg.gen {
                RcGen::Gen3 => Self::bring_up_gen3_port(&cfg, p, platform, &pcie.clock),
                RcGen::Gen4 => gen4::bring_up_gen4_port(&cfg, &pcie.ecam, &p.mmio, p.index, platform, &pcie.clock),
            };
            if cfg.gen == RcGen::Gen4 && !matches!(p.state, PortState::LinkUp { .. }) {
                p.quiesced = true;
            }
        }
        pcie.enumerate(platform);
        Ok(pcie)
    }

    /// One port's power, clocks, PERST# and link training; then its MSI capture.
    fn bring_up_gen3_port(cfg: &PcieConfig, p: &Port<M>, platform: &mut impl PciePlatform, clock: &C) -> PortState {
        let (r, idx) = (&p.mmio, p.index);
        if platform.power_on_port(idx).is_err() {
            return PortState::Disabled;
        }
        let set = |reg: u32, bits: u32| {
            let v = r.r32(reg);
            if v & bits != bits {
                r.w32(reg, v | bits);
            }
        };
        let clear = |reg: u32, bits: u32| r.w32(reg, r.r32(reg) & !bits);
        // Clocks off: the port's ECAM slot is then closed too (`PortState::Disabled`), since a
        // config access to a clock-gated port aborts on the fabric.
        let clocks_off = || {
            clear(port::REFCLK, port::REFCLK_EN | port::REFCLK_CGDIS);
            clear(port::APPCLK, port::APPCLK_EN | port::APPCLK_CGDIS);
        };
        let pre_trained = r.r32(port::LINKSTS) & port::LINKSTS_UP != 0 && r.r32(port::STATUS) & port::STATUS_READY != 0;
        if pre_trained {
            // iBoot trained this link: PERST# and the PHY tunables stay as they are.
            set(port::APPCLK, port::APPCLK_EN);
            set(port::REFCLK, port::REFCLK_EN);
        } else {
            // Auto clock gating stays off while the link trains, so it cannot stall the LTSSM.
            set(port::APPCLK, port::APPCLK_EN | port::APPCLK_CGDIS);
            if poll(clock, APPCLK_READY_TIMEOUT_NS, POLL_STEP_NS, || r.r32(port::STATUS) & port::STATUS_READY != 0).is_err() {
                clear(port::APPCLK, port::APPCLK_EN | port::APPCLK_CGDIS);
                return PortState::Disabled;
            }
            set(port::REFCLK, port::REFCLK_EN | port::REFCLK_CGDIS);
            r.w32(port::PERST, 0);
            if platform.set_perst_gpio(idx, true).is_err() {
                clocks_off();
                return PortState::Disabled;
            }
            clock.wait(T_PVPERL_NS);
            r.w32(port::PERST, port::PERST_OFF);
            if platform.set_perst_gpio(idx, false).is_err() {
                clocks_off();
                return PortState::Disabled;
            }
            clock.wait(PERST_SETTLE_NS);
            set(port::LTSSMCTL, port::LTSSMCTL_START);
            if poll(clock, LINK_UP_TIMEOUT_NS, POLL_STEP_NS, || r.r32(port::LINKSTS) & port::LINKSTS_UP != 0).is_err() {
                clear(port::REFCLK, port::REFCLK_EN | port::REFCLK_CGDIS);
                clear(port::APPCLK, port::APPCLK_CGDIS);
                return PortState::NoLink;
            }
            clock.wait(T_RRS_NS);
            clear(port::APPCLK, port::APPCLK_CGDIS);
            clear(port::REFCLK, port::REFCLK_CGDIS);
        }
        finish_link_up(cfg, r, pre_trained)
    }

    fn enumerate(&mut self, platform: &impl PciePlatform) {
        let mut scan = Scan { ecam: &self.ecam, cfg: &self.cfg, alloc: &mut self.alloc, endpoints: &mut self.endpoints, live: &mut self.live, p2p: &mut self.p2p, next_bus: u16::from(self.cfg.bus_start) + 1, port: 0, mac: None };
        for p in self.ports.iter_mut() {
            let PortState::LinkUp { pre_trained, .. } = p.state else { continue };
            scan.port = p.index;
            scan.mac = platform.adt_mac_for_port(p.index);
            let root = PciAddr::new(self.cfg.segment, self.cfg.bus_start, p.index, 0);
            if let Some((secondary_bus, subordinate_bus)) = scan.bridge(root, true, 0) {
                p.state = PortState::LinkUp { secondary_bus, subordinate_bus, pre_trained };
            }
        }
        self.bindings = alloc::vec![Binding::default(); self.endpoints.len()];
    }

    /// The configuration space of `addr`, gated: a slot no port answers, a bus enumeration did
    /// not number, or a device other than 0 on a point-to-point link reads all ones and takes no
    /// write, without a hardware access.
    pub fn config(&self, addr: PciAddr) -> AppleEcam<'_, M> {
        let c = &self.cfg;
        let open = if addr.bus == c.bus_start {
            let state = self.port_state(addr.dev);
            addr.func == 0 && state != PortState::Disabled && !(c.gen == RcGen::Gen4 && state == PortState::NoLink)
        } else {
            self.live.contains(addr.bus) && (addr.dev == 0 || !self.p2p.contains(addr.bus))
        };
        AppleEcam::new(&self.ecam, c.ecam_len, c.bus_start, c.bus_end, addr, open && addr.segment == c.segment)
    }

    pub fn port_state(&self, port: u8) -> PortState {
        self.ports.iter().find(|p| p.index == port).map_or(PortState::Disabled, |p| p.state)
    }
    pub fn endpoints(&self) -> &[ApplePciEndpoint] {
        &self.endpoints
    }
    pub fn rc_mmio(&self) -> &M {
        &self.rc
    }
    /// The AIC die the MSI vectors' interrupts arrive on.
    pub fn msi_aic_die(&self) -> u32 {
        self.cfg.msi_aic_die
    }
    pub fn find_by_id(&self, vendor: u16, device: u16) -> Option<usize> {
        self.endpoints.iter().position(|e| e.desc.vendor_id == vendor && e.desc.device_id == device)
    }
    pub fn find_by_class(&self, class: u8, subclass: u8, prog_if: Option<u8>) -> Vec<usize> {
        let hit = |e: &ApplePciEndpoint| e.desc.class == class && e.desc.subclass == subclass && prog_if.is_none_or(|p| e.desc.prog_if == p);
        self.endpoints.iter().enumerate().filter(|(_, e)| hit(e)).map(|(i, _)| i).collect()
    }

    /// Convenience matcher for PCIe xHCI controllers (class `0C:03:30`, e.g. ASMedia ASM3142 `1b21:2142`
    /// behind a t6051 root port): returns endpoint indices ready to bind directly to
    /// `makepad_os_core::xhci::Controller::start(bar_mmio, &mut pci_dma, &clock)`.
    pub fn xhci_endpoints(&self) -> Vec<usize> {
        self.find_by_class(PCI_CLASS_SERIAL, PCI_SUBCLASS_USB, Some(PCI_PROG_IF_XHCI))
    }

    fn port_pos(&self, index: u8) -> Option<usize> {
        self.ports.iter().position(|p| p.index == index)
    }

    /// Wakes endpoint from D3hot -> D0 (via `core::pci::begin_power_on`/`finish_power_on`),
    /// programs `PORT_RID2SID` (`rid -> sid`), enables DART stream `sid`, then sets
    /// `PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER`. The returned allocator owns a fresh IOVA pool
    /// for `sid`, so every attached function needs a stream id of its own.
    pub fn attach_dma<D: DartDomain, P: DmaAlloc>(&mut self, ep_idx: usize, dart: D, phys: P, sid: u16) -> Result<ApplePciDmaAlloc<D, P>, HalError> {
        self.attach_dma_with_window(ep_idx, dart, phys, sid, None)
    }

    /// As [`Self::attach_dma`], with an optional firmware IOVA aperture clipped to the DART's address width.
    pub fn attach_dma_with_window<D: DartDomain, P: DmaAlloc>(
        &mut self, ep_idx: usize, mut dart: D, phys: P, sid: u16, iova_window: Option<(u64, u64)>,
    ) -> Result<ApplePciDmaAlloc<D, P>, HalError> {
        let ep = *self.endpoints.get(ep_idx).ok_or(HalError::InvalidArg)?;
        // Stream 0 is the default of every requester without an entry: never hand it out.
        let max_sid = match self.cfg.gen {
            RcGen::Gen3 => 0xff,
            RcGen::Gen4 => port::GEN4_RID2SID_SID_MASK as u16,
        };
        if sid == 0 || sid > max_sid || sid >= dart.num_sids() {
            return Err(HalError::InvalidArg);
        }
        let pos = self.port_pos(ep.port_index).ok_or(HalError::InvalidArg)?;
        if self.ports[pos].state == PortState::Disabled {
            return Err(HalError::Io);
        }
        let va_bits = dart.va_bits();
        let pool = match iova_window {
            Some((base, size)) => {
                let size = match 1u64.checked_shl(u32::from(va_bits)) {
                    Some(top) => size.min(top.saturating_sub(base)),
                    None => size,
                };
                if size == 0 {
                    return Err(HalError::InvalidArg);
                }
                IovaPool::with_window(base, size)
            }
            None => IovaPool::new(va_bits),
        };
        {
            let cfg = self.config(ep.desc.addr);
            if let Some(saved) = begin_power_on(&cfg, ep.pm_cap) {
                self.clock.wait(PCI_PM_D3_DELAY_US * 1000);
                if !finish_power_on(&cfg, ep.pm_cap, &saved) {
                    return Err(HalError::Io);
                }
            }
        }
        let slot = self.program_rid2sid(pos, ep.rid, sid)?;
        if let Err(e) = dart.enable_stream(sid) {
            self.clear_rid2sid(pos, slot);
            return Err(e);
        }
        self.bindings[ep_idx].slot = Some(slot);
        let cfg = self.config(ep.desc.addr);
        cfg.write16(PCI_COMMAND, cfg.read16(PCI_COMMAND) | PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER);
        Ok(ApplePciDmaAlloc::new(dart, phys, sid, pool))
    }

    /// Steers requester `rid` to stream `sid`: its own slot again, else the first free one. The
    /// entry is read back before it counts.
    fn program_rid2sid(&mut self, pos: usize, rid: u16, sid: u16) -> Result<usize, HalError> {
        let p = &mut self.ports[pos];
        let r = &p.mmio;
        let slot = match p.slots.iter().position(|s| *s == Some(rid)) {
            Some(s) => s,
            None => (0..self.cfg.gen.rid2sid_slots()).find(|&s| p.slots[s].is_none() && r.r32(self.cfg.gen.rid2sid_reg(s)) & port::RID2SID_VALID == 0).ok_or(HalError::OutOfMemory)?,
        };
        let reg = self.cfg.gen.rid2sid_reg(slot);
        let entry = match self.cfg.gen {
            RcGen::Gen3 => port::rid2sid_entry(rid, sid),
            RcGen::Gen4 => port::gen4_rid2sid_entry(rid, sid),
        };
        r.w32(reg, entry);
        if r.r32(reg) != entry {
            r.w32(reg, 0);
            p.slots[slot] = None;
            return Err(HalError::Io);
        }
        p.slots[slot] = Some(rid);
        Ok(slot)
    }

    fn clear_rid2sid(&mut self, pos: usize, slot: usize) {
        let p = &mut self.ports[pos];
        p.mmio.w32(self.cfg.gen.rid2sid_reg(slot), 0);
        p.slots[slot] = None;
    }

    /// Allocates an MSI vector, programs endpoint MSI or MSI-X capability with
    /// `msi_doorbell` and vector data, sets `PCI_CMD_INTX_DISABLE`, and returns the
    /// `(vector, aic_irq_id)` pair for `AppleAic::enable`. Returns `Unsupported` if `msi_count == 0`.
    ///
    /// MSI-X is used when the endpoint has it and `msix_bar` (the mapping of BAR
    /// `desc.msix_table_bir`) is given; its table entry 0 carries the vector and entries
    /// `1..msix_table_size` are masked, so a vector the firmware left cannot fire to an old
    /// address. MSI and MSI-X are never on together: enabling one switches the other off first.
    pub fn enable_msi(&mut self, ep_idx: usize, msix_bar: Option<&impl Mmio>) -> Result<(u16, u32), HalError> {
        let ep = *self.endpoints.get(ep_idx).ok_or(HalError::InvalidArg)?;
        if self.port_state(ep.port_index) == PortState::Disabled {
            return Err(HalError::Io);
        }
        if self.cfg.msi_count == 0 {
            return Err(HalError::Unsupported);
        }
        let d = &ep.desc;
        let use_msix = d.msix_cap != 0 && msix_bar.is_some();
        if !use_msix && d.msi_cap == 0 {
            return Err(HalError::Unsupported);
        }
        let vector = match self.bindings[ep_idx].msi {
            Some(v) => v,
            None => {
                let free = (0..self.cfg.msi_count).find(|v| self.msi_bitmap & 1 << v == 0).ok_or(HalError::OutOfMemory)?;
                self.msi_bitmap |= 1 << free;
                self.bindings[ep_idx].msi = Some(free);
                free
            }
        };
        let doorbell = self.cfg.msi_doorbell;
        let cfg = self.config(d.addr);
        match msix_bar {
            Some(bar) if use_msix => {
                if d.msi_cap != 0 {
                    let at = u16::from(d.msi_cap) + 2;
                    cfg.write16(at, cfg.read16(at) & !MSI_CTRL_ENABLE);
                }
                let ctrl_at = u16::from(d.msix_cap) + 2;
                let ctrl = cfg.read16(ctrl_at);
                cfg.write16(ctrl_at, ctrl | MSIX_CTRL_ENABLE | MSIX_CTRL_FUNCTION_MASK);
                for i in 1..u32::from(d.msix_table_size) {
                    let ctl = d.msix_table_offset + i * MSIX_ENTRY_LEN + MSIX_ENTRY_VECTOR_CTRL;
                    bar.w32(ctl, bar.r32(ctl) | MSIX_ENTRY_CTRL_MASKED);
                }
                let e = d.msix_table_offset;
                bar.w32(e + MSIX_ENTRY_ADDR_LO, doorbell as u32);
                bar.w32(e + MSIX_ENTRY_ADDR_HI, (doorbell >> 32) as u32);
                bar.w32(e + MSIX_ENTRY_DATA, u32::from(vector));
                bar.w32(e + MSIX_ENTRY_VECTOR_CTRL, bar.r32(e + MSIX_ENTRY_VECTOR_CTRL) & !MSIX_ENTRY_CTRL_MASKED);
                cfg.write16(ctrl_at, (ctrl | MSIX_CTRL_ENABLE) & !MSIX_CTRL_FUNCTION_MASK);
            }
            _ => {
                if d.msix_cap != 0 {
                    let at = u16::from(d.msix_cap) + 2;
                    cfg.write16(at, cfg.read16(at) & !MSIX_CTRL_ENABLE);
                }
                self.program_msi(d, vector);
            }
        }
        cfg.write16(PCI_COMMAND, cfg.read16(PCI_COMMAND) | PCI_CMD_INTX_DISABLE);
        Ok((vector, self.cfg.msi_aic_base + u32::from(vector)))
    }

    /// Configures a Gen4 (`t8132`) port's 4-register MSI sink (`0xffff_f000`) and enables
    /// 1-vector MSI + `INTX_DISABLE` on `ep_idx` for polled operation with AIC IRQs masked
    /// (`docs/hw-specs/apple-m4-bcm4388-bt.md` §2.5).
    pub fn enable_gen4_polled_msi_sink(&mut self, ep_idx: usize) -> Result<(), HalError> {
        let ep = *self.endpoints.get(ep_idx).ok_or(HalError::InvalidArg)?;
        let pos = self.port_pos(ep.port_index).ok_or(HalError::NotFound)?;
        let target = u8::try_from(usize::from(ep.port_index) * MAX_MSI_VECTORS).map_err(|_| HalError::Unsupported)?;
        self.route_gen4_msi(pos, &ep.desc, target);
        Ok(())
    }

    /// As [`Self::enable_gen4_polled_msi_sink`], over a vector of the endpoint's own, and returns
    /// the AIC line it raises. Every port has [`MAX_MSI_VECTORS`] lines in a row from `aic_base`,
    /// in port order; `count` is how many the platform describes. A port beyond them, or an
    /// endpoint without MSI, is refused before any register is touched.
    pub fn enable_gen4_msi(&mut self, ep_idx: usize, aic_base: u32, count: u32) -> Result<u32, HalError> {
        let ep = *self.endpoints.get(ep_idx).ok_or(HalError::InvalidArg)?;
        let pos = self.port_pos(ep.port_index).ok_or(HalError::NotFound)?;
        if self.port_state(ep.port_index) == PortState::Disabled {
            return Err(HalError::Io);
        }
        let first = u32::from(ep.port_index) * MAX_MSI_VECTORS as u32;
        if self.cfg.gen != RcGen::Gen4 || ep.desc.msi_cap == 0 || aic_base == 0 || first + MAX_MSI_VECTORS as u32 > count {
            return Err(HalError::Unsupported);
        }
        let first = u8::try_from(first).map_err(|_| HalError::Unsupported)?;
        let last = u32::from(first) + MAX_MSI_VECTORS as u32 - 1;
        aic_base.checked_add(last).ok_or(HalError::InvalidArg)?;
        let target = match self.bindings[ep_idx].port_msi {
            Some(target) => target,
            None => {
                let used = &mut self.ports[pos].msi_vectors;
                let free = used.trailing_ones() as u8;
                if usize::from(free) >= MAX_MSI_VECTORS {
                    return Err(HalError::OutOfMemory);
                }
                *used |= 1 << free;
                let target = first + free;
                self.bindings[ep_idx].port_msi = Some(target);
                target
            }
        };
        self.route_gen4_msi(pos, &ep.desc, target);
        Ok(aic_base + u32::from(target))
    }

    /// What the port of an endpoint with a message vector says about it: `INTSTAT`, `MSICFG`,
    /// the doorbell and the vector's map entry.
    pub fn gen4_msi_state(&self, ep_idx: usize) -> Option<[u32; 4]> {
        let target = self.bindings.get(ep_idx)?.port_msi?;
        let p = &self.ports[self.port_pos(self.endpoints[ep_idx].port_index)?];
        (!p.quiesced).then(|| [port::INTSTAT, port::MSICFG, port::GEN4_MSIADDR, port::gen4_msimap_reg(target)].map(|reg| p.mmio.r32(reg)))
    }

    /// The port's side first, so the endpoint's first message finds its way. `target` counts over
    /// all ports: it is the message data, the index of the map entry and the vector that raises.
    fn route_gen4_msi(&self, pos: usize, desc: &PciDeviceDesc, target: u8) {
        let doorbell = self.cfg.msi_doorbell;
        if self.cfg.gen == RcGen::Gen4 {
            let r = &self.ports[pos].mmio;
            r.w32(port::INTMSK, u32::MAX);
            r.w32(port::GEN4_MSIADDR, doorbell as u32);
            r.w32(port::GEN4_MSIADDR_HI, (doorbell >> 32) as u32);
            r.w32(port::gen4_msimap_reg(target), port::GEN4_MSIMAP_ENABLE | u32::from(target));
            r.w32(port::MSICFG, port::MSICFG_EN);
        }
        let cfg = self.config(desc.addr);
        cfg.write16(PCI_COMMAND, cfg.read16(PCI_COMMAND) | PCI_CMD_INTX_DISABLE);
        if desc.msi_cap != 0 {
            if desc.msix_cap != 0 {
                let at = u16::from(desc.msix_cap) + 2;
                cfg.write16(at, cfg.read16(at) & !MSIX_CTRL_ENABLE);
            }
            self.program_msi(desc, u16::from(target));
        }
    }

    /// Points the endpoint's MSI capability at the doorbell and enables one vector.
    fn program_msi(&self, desc: &PciDeviceDesc, vector: u16) {
        let cfg = self.config(desc.addr);
        let doorbell = self.cfg.msi_doorbell;
        let at = u16::from(desc.msi_cap);
        // One vector: Multiple Message Enable (bits 6:4) stays 0.
        let ctrl = cfg.read16(at + 2) & !(MSI_CTRL_ENABLE | 0x70);
        cfg.write16(at + 2, ctrl);
        cfg.write32(at + 4, doorbell as u32);
        let data_at = if ctrl & MSI_CTRL_64BIT != 0 {
            cfg.write32(at + 8, (doorbell >> 32) as u32);
            at + 12
        } else {
            at + 8
        };
        cfg.write16(data_at, vector);
        cfg.write16(at + 2, ctrl | MSI_CTRL_ENABLE);
    }

    /// Disables bus mastering and clears the endpoint's `PORT_RID2SID` entry on teardown/kexec.
    /// Its MSI/MSI-X is switched off and the vector freed.
    pub fn detach_endpoint(&mut self, ep_idx: usize) {
        let Some(ep) = self.endpoints.get(ep_idx).copied() else { return };
        let binding = core::mem::take(&mut self.bindings[ep_idx]);
        if self.port_state(ep.port_index) != PortState::Disabled {
            let cfg = self.config(ep.desc.addr);
            cfg.write16(PCI_COMMAND, cfg.read16(PCI_COMMAND) & !PCI_CMD_BUS_MASTER);
            if ep.desc.msi_cap != 0 {
                let at = u16::from(ep.desc.msi_cap) + 2;
                cfg.write16(at, cfg.read16(at) & !MSI_CTRL_ENABLE);
            }
            if ep.desc.msix_cap != 0 {
                let at = u16::from(ep.desc.msix_cap) + 2;
                cfg.write16(at, cfg.read16(at) & !MSIX_CTRL_ENABLE);
            }
        }
        if let (Some(slot), Some(pos)) = (binding.slot, self.port_pos(ep.port_index)) {
            if !self.ports[pos].quiesced {
                self.clear_rid2sid(pos, slot);
            }
        }
        if let (Some(target), Some(p)) = (binding.port_msi, self.ports.iter_mut().find(|p| p.index == ep.port_index)) {
            p.msi_vectors &= !(1 << (usize::from(target) % MAX_MSI_VECTORS));
            if !p.quiesced {
                p.mmio.w32(port::gen4_msimap_reg(target), 0);
            }
        }
        if let Some(v) = binding.msi {
            self.msi_bitmap &= !(1 << v);
        }
    }

    /// Stops link training, revokes stream mappings and powers down the port for handoff.
    pub fn quiesce_port(&mut self, port_idx: u8, platform: &mut impl PciePlatform) {
        let Some(p) = self.ports.iter_mut().find(|p| p.index == port_idx) else { return };
        if p.state == PortState::Disabled || p.quiesced {
            p.state = PortState::Disabled;
            p.quiesced = true;
            return;
        }
        match self.cfg.gen {
            RcGen::Gen4 => gen4::quiesce_gen4_port(&p.mmio, p.index, platform, &self.clock),
            RcGen::Gen3 => {
                let r = &p.mmio;
                r.w32(port::LTSSMCTL, 0);
                for slot in 0..port::RID2SID_MAX_ENTRIES {
                    r.w32(port::rid2sid_reg(slot), 0);
                }
                r.w32(port::PERST, 0);
                let _ = platform.set_perst_gpio(p.index, true);
                r.w32(port::REFCLK, r.r32(port::REFCLK) & !(port::REFCLK_EN | port::REFCLK_CGDIS));
                r.w32(port::APPCLK, r.r32(port::APPCLK) & !(port::APPCLK_EN | port::APPCLK_CGDIS));
            }
        }
        if let PortState::LinkUp { secondary_bus, subordinate_bus, .. } = p.state {
            for bus in secondary_bus..=subordinate_bus {
                self.live.remove(bus);
            }
        }
        p.slots = [None; port::RID2SID_MAX_ENTRIES];
        p.state = PortState::Disabled;
        p.quiesced = true;
    }
}

pub(crate) fn finish_link_up(cfg: &PcieConfig, r: &impl Mmio, pre_trained: bool) -> PortState {
    r.w32(port::INTSTAT, u32::MAX);
    if cfg.msi_count > 0 {
        r.w32(port::MSIADDR, cfg.msi_doorbell as u32);
        r.w32(port::MSIBASE, 0);
        r.w32(port::MSICFG, port::MSICFG_EN | (cfg.msi_count.trailing_zeros() << port::MSICFG_L2MSINUM_SHIFT));
    }
    // Stale entries from iBoot would steer a requester to a stream this driver does not own.
    for slot in 0..cfg.gen.rid2sid_slots() {
        let reg = cfg.gen.rid2sid_reg(slot);
        if r.r32(reg) & port::RID2SID_VALID != 0 {
            r.w32(reg, 0);
        }
    }
    PortState::LinkUp { secondary_bus: 0, subordinate_bus: 0, pre_trained }
}

/// The enumeration walk, holding the parts of `ApplePcie` it changes.
struct Scan<'a, M: Mmio> {
    ecam: &'a M,
    cfg: &'a PcieConfig,
    alloc: &'a mut OutboundAllocator,
    endpoints: &'a mut Vec<ApplePciEndpoint>,
    live: &'a mut BusSet,
    p2p: &'a mut BusSet,
    next_bus: u16,
    port: u8,
    mac: Option<[u8; 6]>,
}

impl<'a, M: Mmio> Scan<'a, M> {
    fn space(&self, addr: PciAddr) -> AppleEcam<'a, M> {
        AppleEcam::new(self.ecam, self.cfg.ecam_len, self.cfg.bus_start, self.cfg.bus_end, addr, true)
    }

    /// Numbers the bus behind the bridge at `addr`, scans it and opens the bridge's windows
    /// over what was placed behind it. `p2p`: the secondary side is a point-to-point link.
    /// Returns (secondary, subordinate), or None when the bus numbers ran out.
    fn bridge(&mut self, addr: PciAddr, p2p: bool, depth: u32) -> Option<(u8, u8)> {
        if self.next_bus > u16::from(self.cfg.bus_end) {
            return None;
        }
        let secondary = self.next_bus as u8;
        self.next_bus += 1;
        let c = self.space(addr);
        let command = c.read16(PCI_COMMAND);
        c.write16(PCI_COMMAND, command & !(PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER | PCI_IO_SPACE));
        let buses = |sub: u8| u32::from(sub) << 16 | u32::from(secondary) << 8 | u32::from(addr.bus);
        // Wide open while the buses behind are numbered, tightened after.
        c.write32(PCI_BRIDGE_BUSES, buses(self.cfg.bus_end));
        self.live.insert(secondary);
        if p2p {
            self.p2p.insert(secondary);
        }
        self.alloc.align_bridge_window();
        let (mem0, pref0) = self.alloc.cursors();
        self.scan_bus(addr.segment, secondary, p2p, depth + 1);
        self.alloc.align_bridge_window();
        let (mem1, pref1) = self.alloc.cursors();
        let subordinate = (self.next_bus - 1) as u8;
        c.write32(PCI_BRIDGE_BUSES, buses(subordinate));

        let span = |a: Option<u64>, b: Option<u64>| a.zip(b).filter(|(a, b)| b > a);
        let low = |base: u64, end: u64| ((end - 1) >> 16 & 0xFFF0) << 16 | (base >> 16 & 0xFFF0);
        match span(mem0, mem1) {
            Some((base, end)) => c.write32(PCI_BRIDGE_MEM_WINDOW, low(base, end) as u32),
            None => c.write32(PCI_BRIDGE_MEM_WINDOW, 0x0000_FFF0),
        }
        match span(pref0, pref1) {
            Some((base, end)) => {
                c.write32(PCI_BRIDGE_PREF_BASE_HI, (base >> 32) as u32);
                c.write32(PCI_BRIDGE_PREF_LIMIT_HI, ((end - 1) >> 32) as u32);
                c.write32(PCI_BRIDGE_PREF_WINDOW, low(base, end) as u32 | 0x0001_0001);
            }
            None => {
                c.write32(PCI_BRIDGE_PREF_WINDOW, 0x0000_FFF0);
                c.write32(PCI_BRIDGE_PREF_BASE_HI, 0);
                c.write32(PCI_BRIDGE_PREF_LIMIT_HI, 0);
            }
        }
        c.write16(PCI_COMMAND, (command & !PCI_IO_SPACE) | PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER);
        Some((secondary, subordinate))
    }

    fn scan_bus(&mut self, segment: u16, bus: u8, p2p: bool, depth: u32) {
        let devices = if p2p { 1 } else { 32 };
        for dev in 0..devices {
            for func in 0..PCI_FUNCTIONS {
                let addr = PciAddr::new(segment, bus, dev, func);
                let c = self.space(addr);
                if c.read32(PCI_VENDOR_ID) as u16 == 0xFFFF {
                    if func == 0 {
                        break;
                    }
                    continue;
                }
                let header = c.read8(PCI_HEADER_TYPE);
                if header & PCI_HEADER_KIND_MASK == PCI_HEADER_KIND_BRIDGE {
                    if depth < MAX_BRIDGE_DEPTH {
                        let kind = port_type(&c);
                        self.bridge(addr, kind == Some(pcie_cap::TYPE_ROOT_PORT) || kind == Some(pcie_cap::TYPE_DOWNSTREAM), depth);
                    }
                } else if header & PCI_HEADER_KIND_MASK == 0 {
                    self.endpoint(addr);
                }
                if func == 0 && header & PCI_HEADER_MULTI_FUNCTION == 0 {
                    break;
                }
            }
        }
    }

    /// Records a function and places its memory BARs. Decoding and bus mastering stay off.
    fn endpoint(&mut self, addr: PciAddr) {
        let c = self.space(addr);
        c.write16(PCI_COMMAND, c.read16(PCI_COMMAND) & !(PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER | PCI_IO_SPACE));
        let mut desc = describe(&c, addr);
        let mut bars = [ApplePciBar::default(); PCI_MAX_BARS];
        for (i, bar) in desc.bars.iter_mut().enumerate() {
            if bar.size == 0 {
                continue;
            }
            if bar.flags & PCI_BAR_IO != 0 {
                // Nothing maps I/O space on Apple Silicon: recorded, never placed.
                bars[i] = ApplePciBar { size: bar.size, flags: bar.flags, ..ApplePciBar::default() };
                continue;
            }
            let reg = PCI_BAR0 + 4 * i as u16;
            match self.alloc.alloc_bar(bar.size, bar.flags & PCI_BAR_64BIT != 0, bar.flags & PCI_BAR_PREFETCH != 0) {
                Ok((pci, cpu)) => {
                    c.write32(reg, pci as u32);
                    if bar.flags & PCI_BAR_64BIT != 0 {
                        c.write32(reg + 4, (pci >> 32) as u32);
                    }
                    bar.phys = cpu;
                    bars[i] = ApplePciBar { pci_bus: pci, cpu_phys: cpu, size: bar.size, flags: bar.flags };
                }
                Err(_) => {
                    bar.flags |= PCI_BAR_UNASSIGNED;
                    bars[i] = ApplePciBar { size: bar.size, flags: bar.flags, ..ApplePciBar::default() };
                }
            }
        }
        let rid = u16::from(addr.bus) << 8 | u16::from(addr.dev) << 3 | u16::from(addr.func);
        let pm_cap = find_cap(&c, PCI_CAP_ID_PM);
        self.endpoints.push(ApplePciEndpoint { port_index: self.port, desc, bars, rid, pm_cap, adt_mac: self.mac });
    }
}

/// The Device/Port Type of a function's PCI Express capability.
fn port_type(c: &impl ConfigAccess) -> Option<u16> {
    let at = find_cap(c, PCI_CAP_ID_EXP);
    (at != 0).then(|| (c.read16(u16::from(at) + pcie_cap::FLAGS) >> pcie_cap::PORT_TYPE_SHIFT) & pcie_cap::PORT_TYPE_MASK)
}
