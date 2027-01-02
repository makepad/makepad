//! The mock 2.5 GbE NIC (`10ec:8125`) on the PCIe bus of a `makepad-kvm` run (lane 5C).
//!
//! ```text
//! ECAM page of 00:02.0        configuration space                          MMIO exits
//! 0xC800_0000 .. 0xC801_0000  BAR2: the registers                          MMIO exits
//! 0xC801_0000 .. 0xC801_4000  BAR4: MSI-X table, pending bits at +0x800    MMIO exits
//! ```
//! `MockR8125` is the device as its driver sees it, and nothing else: configuration space with
//! sizable BARs and an MSI-X capability, the registers `makepad_os_core::r8125` names, the two
//! descriptor rings in guest memory, and one interrupt message. It runs on any host, so the
//! tests below drive it with the kernel's own driver logic. `MockNic` (Linux) puts it behind a
//! lock in the monitor and raises its message with `KVM_SIGNAL_MSI`.
//!
//! What the model keeps from the real chip, because the driver depends on it:
//! - Nothing answers in the BARs until memory decoding is on, and the chip neither reads nor
//!   writes guest memory nor raises its message until it may master the bus.
//! - The message is raised when `status & mask` goes from zero to non-zero, never again while
//!   it stays non-zero: a driver that leaves a status bit standing hears nothing more.
//! - A transmit poll sends every descriptor the driver handed over, in ring order, and gives
//!   each back. Transmission is complete before the register write returns.
//! - A received frame is padded to 60 bytes, gets its 4-byte frame check sequence, and goes
//!   into the next descriptor the driver owns up to. With none left the frame waits (as in the
//!   chip's FIFO, here up to `RX_BACKLOG` frames) and the status says so; it goes in as soon
//!   as the driver touches a register after giving descriptors back.
//! - The PHY starts powered down with the 2.5 Gb/s advertisement; negotiation takes no
//!   time, so the link follows the PHY registers and the cable at once.
//!
//! What it leaves out: the multicast hash (any non-zero filter passes every multicast frame),
//! checksum and VLAN offload, the I/O BAR's registers, and legacy and plain-MSI interrupts.

// On a host that cannot run the monitor only the tests use the model.
#![cfg_attr(not(all(target_os = "linux", target_arch = "x86_64")), allow(dead_code))]

use makepad_os_core::pci::{MSIX_CTRL_ENABLE, MSIX_CTRL_FUNCTION_MASK, MSIX_ENTRY_CTRL_MASKED, MSIX_ENTRY_LEN, PCI_CMD_BUS_MASTER, PCI_CMD_INTX_DISABLE, PCI_CMD_MEM_SPACE};
use makepad_os_core::r8125::*;
use std::collections::VecDeque;

/// Where the NIC sits: bus 0, device 2, function 0.
pub const DEVFN: (u8, u8, u8) = (0, 2, 0);
pub const BAR2_PHYS: u64 = 0xC800_0000;
pub const BAR2_LEN: u64 = 0x1_0000;
pub const BAR4_PHYS: u64 = 0xC801_0000;
pub const BAR4_LEN: u64 = 0x4000;
pub const MSIX_ENTRIES: usize = 32;
/// The pending bits' offset in BAR4.
pub const MSIX_PBA_OFFSET: u32 = 0x800;
/// The chip this is: the second revision of the family.
pub const MOCK_XID: u16 = 0x641;
/// Frames that wait for a receive descriptor. Beyond this many the oldest goes.
pub const RX_BACKLOG: usize = 1024;

const CFG_ID: u32 = 0x8125_10EC;
const CFG_CLASS_REV: u32 = 0x0200_0005;
const CFG_STATUS_CAP_LIST: u32 = 1 << 20;
const CAP_PM: u32 = 0x40;
const CAP_PCIE: u32 = 0x70;
const CAP_MSIX: u32 = 0xB0;
/// BAR0 is 256 bytes of I/O ports, BAR2 and BAR4 are 64-bit memory.
const BAR_MASKS: [u32; 6] = [0xFFFF_FF00, 0, !(BAR2_LEN as u32 - 1), u32::MAX, !(BAR4_LEN as u32 - 1), u32::MAX];
const BAR_KINDS: [u32; 6] = [1, 0, 4, 0, 4, 0];
const PCI_CMD_IO_SPACE: u16 = 1 << 0;
/// The longest frame a transmit descriptor chain may hold.
const TX_MAX_FRAME: usize = 16 << 10;
/// A transmit descriptor's length field.
const TX_LEN_MASK: u32 = 0xFFFF;
const RX_ACCEPT_ALL_PHYS: u32 = 1 << 0;
/// The registers of BAR2 the model holds: `(offset, bytes)`. Everything else reads zero.
const REGS: [(u32, u32); 17] = [
    (reg::IDR0, 6),
    (reg::MAR0, 8),
    (reg::TNPDS_LO, 8),
    (reg::CHIP_CMD, 1),
    (reg::INTR_MASK, 4),
    (reg::INTR_STATUS, 4),
    (reg::TX_CONFIG, 4),
    (reg::RX_CONFIG, 4),
    (reg::CFG9346, 1),
    (reg::PHY_STATUS, 2),
    (reg::TX_POLL, 2),
    (reg::GPHY_OCP, 4),
    (reg::RX_MAX_SIZE, 2),
    (reg::CPLUS_CMD, 2),
    (reg::INTR_MITIGATE, 2),
    (reg::RDSAR_LO, 8),
    (reg::IDR_BACKUP, 6),
];

/// Guest memory by guest-physical address. False when any byte of the span is not RAM.
pub trait GuestMem {
    fn read(&self, gpa: u64, dst: &mut [u8]) -> bool;
    fn write(&self, gpa: u64, src: &[u8]) -> bool;
}

/// Where the device's interrupt message goes.
pub trait MsiSink {
    fn msi(&self, addr: u64, data: u32);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Frames the guest sent.
    pub tx_frames: u64,
    /// Frames put into the guest's receive ring.
    pub rx_frames: u64,
    /// Frames for the guest that were lost: the receiver was off, the address filter refused
    /// them, they were too long, or the backlog overflowed.
    pub rx_dropped: u64,
    /// Interrupt messages raised.
    pub msis: u64,
    /// Times the driver restarted the PHY's negotiation.
    pub autoneg_restarts: u64,
    /// Times the link came up or went down.
    pub link_changes: u64,
    /// Frames for the guest that arrived while the receiver was off or the function could not
    /// master the bus (they are among `rx_dropped`).
    pub rx_while_off: u64,
    /// Writes into guest memory: receive data and descriptors, transmit descriptors.
    pub dma_writes: u64,
    /// Those of them made while both directions were off or the function could not master
    /// the bus. A chip never makes one: the count is the proof that the model has no such path.
    pub dma_writes_while_off: u64,
    /// Frames, either way, that met a link that was down. They are lost, as on a cable.
    pub no_link: u64,
}

fn mac_u64(mac: [u8; 6]) -> u64 {
    u64::from_le_bytes([mac[0], mac[1], mac[2], mac[3], mac[4], mac[5], 0, 0])
}

/// The Ethernet frame check sequence (CRC-32, reflected, as it goes on the wire).
fn fcs(frame: &[u8]) -> [u8; 4] {
    let mut crc = u32::MAX;
    for &byte in frame {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    (!crc).to_le_bytes()
}

pub struct MockR8125 {
    command: u16,
    bars: [u32; 6],
    pm_csr: u16,
    msix_ctrl: u16,
    msix: [[u32; 4]; MSIX_ENTRIES],
    /// Message 0 is owed: it was raised while it could not be delivered.
    msix_pending: bool,

    factory_mac: [u8; 6],
    idr: u64,
    mar: u64,
    tnpds: u64,
    rdsar: u64,
    chip_cmd: u8,
    intr_mask: u32,
    intr_status: u32,
    tx_config: u32,
    rx_config: u32,
    cfg9346: u8,
    gphy_ocp: u32,
    rx_max_size: u16,
    cplus_cmd: u16,
    intr_mitigate: u16,
    /// The PHY's OCP registers, indexed by half their (even) address.
    phy: Vec<u16>,
    cable_up: bool,
    cable_mbps: u16,
    /// How long a negotiation takes (0: no time at all).
    negotiate_ns: u64,
    /// The time, as `tick` last told it.
    now_ns: u64,
    /// The negotiation under way, or the last one, ends at this time.
    link_at: u64,
    /// That negotiation offered 2.5 Gb/s.
    negotiated_2500: bool,

    /// `status & mask` was non-zero when last looked at.
    irq_level: bool,
    tx_idx: u64,
    rx_idx: u64,
    backlog: VecDeque<Vec<u8>>,
    pub stats: Stats,
}

impl MockR8125 {
    /// The chip after power-on with firmware-assigned BARs, a 2.5 Gb/s cable plugged in. Its
    /// PHY sleeps, set to negotiate and to offer 2.5 Gb/s, as the chip's own defaults are.
    pub fn new(mac: [u8; 6]) -> Self {
        let mut phy = vec![0u16; 0x8000];
        phy[(OCP_BMCR / 2) as usize] = BMCR_AUTONEG_ENABLE | BMCR_POWER_DOWN;
        phy[(OCP_ADV_2500 / 2) as usize] = ADV_2500_FULL;
        Self {
            command: 0,
            bars: [BAR_KINDS[0], 0, BAR2_PHYS as u32 | BAR_KINDS[2], (BAR2_PHYS >> 32) as u32, BAR4_PHYS as u32 | BAR_KINDS[4], (BAR4_PHYS >> 32) as u32],
            pm_csr: 0,
            msix_ctrl: 0,
            msix: [[0, 0, 0, MSIX_ENTRY_CTRL_MASKED]; MSIX_ENTRIES],
            msix_pending: false,
            factory_mac: mac,
            idr: mac_u64(mac),
            mar: 0,
            tnpds: 0,
            rdsar: 0,
            chip_cmd: 0,
            intr_mask: 0,
            intr_status: 0,
            tx_config: u32::from(MOCK_XID) << XID_SHIFT,
            rx_config: 0,
            cfg9346: CFG9346_LOCK,
            gphy_ocp: 0,
            rx_max_size: 0,
            cplus_cmd: CPLUS_RX_CHECKSUM | CPLUS_RX_VLAN_STRIP,
            intr_mitigate: 0,
            phy,
            cable_up: true,
            cable_mbps: 2500,
            negotiate_ns: 0,
            now_ns: 0,
            link_at: 0,
            negotiated_2500: false,
            irq_level: false,
            tx_idx: 0,
            rx_idx: 0,
            backlog: VecDeque::new(),
            stats: Stats::default(),
        }
    }

    // ---- configuration space ----------------------------------------------------------------

    pub fn cfg_read32(&self, off: u16) -> u32 {
        match u32::from(off & 0xFFC) {
            0x00 | 0x2C => CFG_ID,
            0x04 => u32::from(self.command) | CFG_STATUS_CAP_LIST,
            0x08 => CFG_CLASS_REV,
            at @ 0x10..=0x24 => self.bars[(at as usize - 0x10) / 4],
            0x34 => CAP_PM,
            0x3C => 0x0000_01FF, // pin A, routed to no line
            CAP_PM => 0x0003_0001 | CAP_PCIE << 8,
            0x44 => u32::from(self.pm_csr),
            CAP_PCIE => 0x0002_0010 | CAP_MSIX << 8, // an endpoint, capability version 2
            CAP_MSIX => 0x0011 | u32::from(self.msix_ctrl | (MSIX_ENTRIES as u16 - 1)) << 16,
            0xB4 => 4,                   // the table: BAR4 + 0
            0xB8 => MSIX_PBA_OFFSET | 4, // the pending bits: BAR4 + 0x800
            _ => 0,
        }
    }

    pub fn cfg_write32(&mut self, off: u16, value: u32, irq: &impl MsiSink) {
        match u32::from(off & 0xFFC) {
            0x04 => self.command = value as u16 & (PCI_CMD_IO_SPACE | PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER | PCI_CMD_INTX_DISABLE),
            at @ 0x10..=0x24 => {
                let i = (at as usize - 0x10) / 4;
                self.bars[i] = (value & BAR_MASKS[i]) | BAR_KINDS[i];
            }
            0x44 => self.pm_csr = value as u16 & 3,
            CAP_MSIX => self.msix_ctrl = (value >> 16) as u16 & (MSIX_CTRL_ENABLE | MSIX_CTRL_FUNCTION_MASK),
            _ => {}
        }
        self.flush_msix(irq);
    }

    fn mem_decoded(&self) -> bool {
        self.command & PCI_CMD_MEM_SPACE != 0
    }

    fn bus_master(&self) -> bool {
        self.command & PCI_CMD_BUS_MASTER != 0
    }

    // ---- BAR4: the MSI-X table --------------------------------------------------------------

    pub fn bar4_read32(&self, off: u32) -> u32 {
        let entry = (off / MSIX_ENTRY_LEN) as usize;
        if !self.mem_decoded() {
            u32::MAX
        } else if entry < MSIX_ENTRIES {
            self.msix[entry][(off % MSIX_ENTRY_LEN) as usize / 4]
        } else if off & !3 == MSIX_PBA_OFFSET {
            u32::from(self.msix_pending)
        } else {
            0
        }
    }

    pub fn bar4_write32(&mut self, off: u32, value: u32, irq: &impl MsiSink) {
        let (entry, word) = ((off / MSIX_ENTRY_LEN) as usize, (off % MSIX_ENTRY_LEN) as usize / 4);
        if self.mem_decoded() && entry < MSIX_ENTRIES {
            self.msix[entry][word] = if word == 3 { value & MSIX_ENTRY_CTRL_MASKED } else { value };
            self.flush_msix(irq);
        }
    }

    /// Delivers message 0 if it is owed and nothing masks it any more.
    fn flush_msix(&mut self, irq: &impl MsiSink) {
        let [addr_lo, addr_hi, data, ctrl] = self.msix[0];
        let open = self.bus_master() && self.msix_ctrl & MSIX_CTRL_ENABLE != 0 && self.msix_ctrl & MSIX_CTRL_FUNCTION_MASK == 0 && ctrl & MSIX_ENTRY_CTRL_MASKED == 0;
        if self.msix_pending && open {
            self.msix_pending = false;
            self.stats.msis += 1;
            irq.msi(u64::from(addr_lo) | u64::from(addr_hi) << 32, data);
        }
    }

    /// Raises the message on the edge where `status & mask` becomes non-zero.
    fn update_irq(&mut self, irq: &impl MsiSink) {
        let level = self.intr_status & self.intr_mask != 0;
        if level && !self.irq_level {
            self.msix_pending = true;
        }
        self.irq_level = level;
        self.flush_msix(irq);
    }

    // ---- BAR2: the registers ----------------------------------------------------------------

    /// The PHY is awake and has a cable: it negotiates, or has a link.
    fn phy_ready(&self) -> bool {
        self.cable_up && self.phy[(OCP_BMCR / 2) as usize] & BMCR_POWER_DOWN == 0
    }

    /// A negotiation starts now, with what the PHY offers now. Until it ends there is no link.
    fn negotiate(&mut self) {
        self.link_at = self.now_ns.saturating_add(self.negotiate_ns);
        self.negotiated_2500 = self.phy[(OCP_ADV_2500 / 2) as usize] & ADV_2500_FULL != 0;
    }

    /// Runs `change` and records what it did to the link: a change sets `INTR_LINK_CHG`.
    fn with_link_watch(&mut self, change: impl FnOnce(&mut Self)) {
        let before = self.phy_status();
        change(self);
        if self.phy_status() != before {
            self.intr_status |= INTR_LINK_CHG;
            self.stats.link_changes += 1;
        }
    }

    fn link_up(&self) -> bool {
        self.phy_status() & PHY_STATUS_LINK != 0
    }

    fn phy_status(&self) -> u16 {
        if !self.phy_ready() || self.now_ns < self.link_at {
            return 0;
        }
        let speed = match self.cable_mbps {
            2500.. if self.negotiated_2500 => PHY_STATUS_2500M,
            1000.. => PHY_STATUS_1000M,
            100.. => PHY_STATUS_100M,
            _ => PHY_STATUS_10M,
        };
        PHY_STATUS_LINK | PHY_STATUS_FULL_DUPLEX | speed
    }

    fn reg_get(&self, at: u32) -> u64 {
        match at {
            reg::IDR0 => self.idr,
            reg::MAR0 => self.mar,
            reg::TNPDS_LO => self.tnpds,
            reg::CHIP_CMD => u64::from(self.chip_cmd),
            reg::INTR_MASK => u64::from(self.intr_mask),
            reg::INTR_STATUS => u64::from(self.intr_status),
            reg::TX_CONFIG => u64::from(self.tx_config),
            reg::RX_CONFIG => u64::from(self.rx_config),
            reg::CFG9346 => u64::from(self.cfg9346),
            reg::PHY_STATUS => u64::from(self.phy_status()),
            reg::GPHY_OCP => u64::from(self.gphy_ocp),
            reg::RX_MAX_SIZE => u64::from(self.rx_max_size),
            reg::CPLUS_CMD => u64::from(self.cplus_cmd),
            reg::INTR_MITIGATE => u64::from(self.intr_mitigate),
            reg::RDSAR_LO => self.rdsar,
            reg::IDR_BACKUP => mac_u64(self.factory_mac),
            _ => 0, // the transmit poll reads zero
        }
    }

    /// The soft reset: both directions off, no interrupt, no ring, nothing waiting. The
    /// station address is the factory one again. The PHY and the PCI side keep their state.
    fn chip_reset(&mut self) {
        (self.chip_cmd, self.intr_mask, self.intr_status, self.irq_level, self.msix_pending) = (0, 0, 0, false, false);
        (self.tnpds, self.rdsar, self.tx_idx, self.rx_idx) = (0, 0, 0, 0);
        (self.rx_config, self.cfg9346, self.idr) = (0, CFG9346_LOCK, mac_u64(self.factory_mac));
        self.tx_config &= XID_MASK << XID_SHIFT;
        self.backlog.clear();
    }

    /// One PHY access through `GPHY_OCP`: done by the time the driver looks again. A PHY that
    /// wakes up negotiates, and so does one told to start again; what it offers is what its
    /// registers hold at that moment, so a changed offer shows only after a new negotiation.
    fn phy_access(&mut self, value: u32) {
        let index = ((value >> 16) & 0x7FFF) as usize;
        if value & OCP_FLAG == 0 {
            self.gphy_ocp = OCP_FLAG | (value & 0x7FFF_0000) | u32::from(self.phy[index]);
            return;
        }
        let mut data = value as u16;
        let restart = index == (OCP_BMCR / 2) as usize && data & BMCR_RESTART_AUTONEG != 0;
        if restart {
            data &= !BMCR_RESTART_AUTONEG; // the bit clears itself
            self.stats.autoneg_restarts += 1;
        }
        let was_ready = self.phy_ready();
        self.phy[index] = data;
        if self.phy_ready() && (restart || !was_ready) {
            self.negotiate();
        }
        self.gphy_ocp = value & !OCP_FLAG;
    }

    /// A write of the bytes under `mask` of the register at `at`.
    fn reg_set(&mut self, at: u32, value: u64, mask: u64, mem: &impl GuestMem, sent: &mut Vec<Vec<u8>>) {
        let merged = (self.reg_get(at) & !mask) | (value & mask);
        match at {
            // The station address takes writes only while the configuration is unlocked.
            reg::IDR0 if self.cfg9346 == CFG9346_UNLOCK => self.idr = merged,
            reg::MAR0 => self.mar = merged,
            reg::TNPDS_LO => (self.tnpds, self.tx_idx) = (merged, 0),
            reg::RDSAR_LO => (self.rdsar, self.rx_idx) = (merged, 0),
            reg::CHIP_CMD if value as u8 & CMD_RESET != 0 => self.chip_reset(),
            reg::CHIP_CMD => self.chip_cmd = merged as u8 & (CMD_RX_ENABLE | CMD_TX_ENABLE),
            reg::INTR_MASK => self.intr_mask = merged as u32,
            reg::INTR_STATUS => self.intr_status &= !((value & mask) as u32), // write 1 clears
            reg::TX_CONFIG => self.tx_config = (merged as u32 & !(XID_MASK << XID_SHIFT)) | (self.tx_config & (XID_MASK << XID_SHIFT)),
            reg::RX_CONFIG => self.rx_config = merged as u32,
            reg::CFG9346 => self.cfg9346 = merged as u8,
            reg::TX_POLL if value & mask & u64::from(TX_POLL_QUEUE0) != 0 => self.run_tx(mem, sent),
            reg::GPHY_OCP => self.with_link_watch(|chip| chip.phy_access(merged as u32)),
            reg::RX_MAX_SIZE => self.rx_max_size = merged as u16,
            reg::CPLUS_CMD => self.cplus_cmd = merged as u16,
            reg::INTR_MITIGATE => self.intr_mitigate = merged as u16,
            _ => {} // read-only
        }
    }

    /// A guest read of `len` (at most 8) bytes at `off` of BAR2.
    pub fn bar2_read(&self, off: u32, len: usize) -> u64 {
        if !self.mem_decoded() {
            return u64::MAX;
        }
        let mut out = 0u64;
        for i in 0..len.min(8) as u32 {
            let byte = off + i;
            if let Some(&(at, _)) = REGS.iter().find(|&&(at, width)| (at..at + width).contains(&byte)) {
                out |= ((self.reg_get(at) >> ((byte - at) * 8)) & 0xFF) << (i * 8);
            }
        }
        out
    }

    /// A guest write of `len` (at most 8) bytes at `off` of BAR2. Frames the write made the
    /// chip transmit are appended to `sent`.
    pub fn bar2_write(&mut self, off: u32, len: usize, value: u64, mem: &impl GuestMem, irq: &impl MsiSink, sent: &mut Vec<Vec<u8>>) {
        if !self.mem_decoded() {
            return;
        }
        for (at, width) in REGS {
            let (mut v, mut mask) = (0u64, 0u64);
            for i in 0..len.min(8) as u32 {
                let byte = off + i;
                if (at..at + width).contains(&byte) {
                    let shift = (byte - at) * 8;
                    v |= ((value >> (i * 8)) & 0xFF) << shift;
                    mask |= 0xFF << shift;
                }
            }
            if mask != 0 {
                self.reg_set(at, v, mask, mem, sent);
            }
        }
        // An acknowledgement that emptied the status lets the line fall before anything new
        // raises it again.
        self.update_irq(irq);
        // The driver may have given descriptors back since the last look.
        self.fill_rx(mem);
        self.update_irq(irq);
    }

    // ---- the rings --------------------------------------------------------------------------

    fn read_desc(mem: &impl GuestMem, at: u64) -> Option<Desc> {
        let mut bytes = [0u8; DESC_LEN];
        mem.read(at, &mut bytes).then(|| Desc::from_le_bytes(bytes))
    }

    /// Sends every descriptor the driver handed over, from where the last poll stopped.
    fn run_tx(&mut self, mem: &impl GuestMem, sent: &mut Vec<Vec<u8>>) {
        if self.chip_cmd & CMD_TX_ENABLE == 0 || !self.bus_master() {
            return;
        }
        let mut frame = Vec::new();
        // One poll walks the ring at most once.
        for _ in 0..RING_LEN {
            let at = self.tnpds.wrapping_add(self.tx_idx * DESC_LEN as u64);
            let Some(desc) = Self::read_desc(mem, at) else {
                self.intr_status |= INTR_SYS_ERR;
                return;
            };
            if desc.opts1 & DESC_OWN == 0 {
                return;
            }
            if desc.opts1 & FIRST_FRAG != 0 {
                frame.clear();
            }
            let (start, len) = (frame.len(), (desc.opts1 & TX_LEN_MASK) as usize);
            frame.resize(start + len, 0);
            if frame.len() > TX_MAX_FRAME || !mem.read(desc.addr, &mut frame[start..]) || !self.dma_write(mem, at, &(desc.opts1 & !DESC_OWN).to_le_bytes()) {
                self.intr_status |= INTR_SYS_ERR;
                return;
            }
            self.tx_idx = if desc.opts1 & RING_END != 0 { 0 } else { self.tx_idx + 1 };
            if desc.opts1 & LAST_FRAG != 0 {
                // The chip is done with the frame either way; without a link it went nowhere.
                if self.link_up() {
                    sent.push(core::mem::take(&mut frame));
                    self.stats.tx_frames += 1;
                } else {
                    self.stats.no_link += 1;
                }
                self.intr_status |= INTR_TX_OK;
            }
        }
    }

    fn accepts(&self, frame: &[u8]) -> bool {
        let Some(dst) = frame.first_chunk::<6>() else { return false };
        let config = self.rx_config;
        config & RX_ACCEPT_ALL_PHYS != 0
            || (config & RX_ACCEPT_BROADCAST != 0 && *dst == [0xFF; 6])
            || (config & RX_ACCEPT_MULTICAST != 0 && dst[0] & 1 != 0 && *dst != [0xFF; 6] && self.mar != 0)
            || (config & RX_ACCEPT_MY_PHYS != 0 && mac_u64(*dst) == self.idr)
    }

    /// One write into guest memory, counted; and counted apart when the chip could not have
    /// made it.
    fn dma_write(&mut self, mem: &impl GuestMem, gpa: u64, bytes: &[u8]) -> bool {
        self.stats.dma_writes += 1;
        if self.chip_cmd & (CMD_RX_ENABLE | CMD_TX_ENABLE) == 0 || !self.bus_master() {
            self.stats.dma_writes_while_off += 1;
        }
        mem.write(gpa, bytes)
    }

    /// Moves waiting frames into the receive descriptors the driver owns up to. Nothing
    /// moves while the receiver is off or the function may not master the bus: a frame that
    /// was waiting when the driver stopped the chip stays in the chip.
    fn fill_rx(&mut self, mem: &impl GuestMem) {
        if self.chip_cmd & CMD_RX_ENABLE == 0 || !self.bus_master() {
            return;
        }
        while let Some(frame) = self.backlog.front() {
            let at = self.rdsar.wrapping_add(self.rx_idx * DESC_LEN as u64);
            let Some(desc) = Self::read_desc(mem, at) else {
                self.intr_status |= INTR_SYS_ERR;
                return;
            };
            if desc.opts1 & DESC_OWN == 0 {
                self.intr_status |= INTR_RX_DESC_UNAVAIL;
                return;
            }
            // As on the wire: at least 60 bytes, then the frame check sequence.
            let mut wire = frame.clone();
            wire.resize(wire.len().max(makepad_os_core::net_proto::ETH_MIN_FRAME), 0);
            let check = fcs(&wire);
            wire.extend_from_slice(&check);
            self.backlog.pop_front();
            if wire.len() > usize::from(self.rx_max_size) || wire.len() > (desc.opts1 & RX_LEN_MASK) as usize {
                self.stats.rx_dropped += 1;
                self.intr_status |= INTR_RX_ERR;
                continue;
            }
            // The first word, which hands the descriptor to the driver, goes last.
            let done = (desc.opts1 & RING_END) | FIRST_FRAG | LAST_FRAG | wire.len() as u32;
            if !self.dma_write(mem, desc.addr, &wire) || !self.dma_write(mem, at + 4, &0u32.to_le_bytes()) || !self.dma_write(mem, at, &done.to_le_bytes()) {
                self.intr_status |= INTR_SYS_ERR;
                return;
            }
            self.rx_idx = if desc.opts1 & RING_END != 0 { 0 } else { self.rx_idx + 1 };
            self.stats.rx_frames += 1;
            self.intr_status |= INTR_RX_OK;
        }
    }

    /// One frame from the network for the guest.
    pub fn deliver(&mut self, frame: Vec<u8>, mem: &impl GuestMem, irq: &impl MsiSink) {
        let off = self.chip_cmd & CMD_RX_ENABLE == 0 || !self.bus_master();
        if off || !self.accepts(&frame) {
            self.stats.rx_dropped += 1;
            self.stats.rx_while_off += u64::from(off);
            return;
        }
        if !self.link_up() {
            self.stats.no_link += 1;
            return;
        }
        if self.backlog.len() == RX_BACKLOG {
            self.backlog.pop_front();
            self.stats.rx_dropped += 1;
        }
        self.backlog.push_back(frame);
        self.fill_rx(mem);
        self.update_irq(irq);
    }

    /// Plugs the cable in at `mbps`, or pulls it. A PHY that is awake negotiates anew.
    // The monitor's cable never moves; the tests move it.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn set_link(&mut self, up: bool, mbps: u16, irq: &impl MsiSink) {
        self.with_link_watch(|chip| {
            (chip.cable_up, chip.cable_mbps) = (up, mbps);
            if chip.phy_ready() {
                chip.negotiate();
            }
        });
        self.update_irq(irq);
    }

    /// The link-delay knob: a negotiation takes `ns` from now on (0: no time, the default).
    /// With a delay the link comes up at a later `tick`, by its interrupt alone.
    pub fn set_negotiation_ns(&mut self, ns: u64) {
        self.negotiate_ns = ns;
    }

    /// Time has come to `now_ns` (it never goes back): a negotiation that ended brings the
    /// link up and raises `INTR_LINK_CHG`.
    pub fn tick(&mut self, now_ns: u64, irq: &impl MsiSink) {
        self.with_link_watch(|chip| chip.now_ns = chip.now_ns.max(now_ns));
        self.update_irq(irq);
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use host::MockNic;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) use host::Msi;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod host {
    use super::*;
    use crate::kvm_abi::{ioctl, KvmMsi, KVM_SIGNAL_MSI};
    use crate::mock_nv::ECAM_PHYS;
    use crate::virtio_mmio::GuestRam;
    use makepad_os_core::pci::ecam_offset;
    use std::sync::{Mutex, MutexGuard};

    impl GuestMem for GuestRam {
        fn read(&self, gpa: u64, dst: &mut [u8]) -> bool {
            makepad_os_core::virtio::GuestMem::read(self, gpa, dst).is_ok()
        }
        fn write(&self, gpa: u64, src: &[u8]) -> bool {
            makepad_os_core::virtio::GuestMem::write(self, gpa, src).is_ok()
        }
    }

    /// Where a mock device's interrupt message goes: into the VM, as an MSI.
    pub(crate) struct Msi {
        pub(crate) vm_fd: i32,
    }

    impl MsiSink for Msi {
        fn msi(&self, addr: u64, data: u32) {
            let msi = KvmMsi { address_lo: addr as u32, address_hi: (addr >> 32) as u32, data, flags: 0, devid: 0, pad: [0; 12] };
            if unsafe { ioctl(self.vm_fd, KVM_SIGNAL_MSI, &msi as *const KvmMsi) } < 0 {
                eprintln!("[makepad-kvm] mock device: KVM_SIGNAL_MSI {addr:#x}/{data:#x}: {}", std::io::Error::last_os_error());
            }
        }
    }

    /// A guest access of `len` (at most 8) bytes at `at`, through 32-bit register accesses
    /// (`rw(reg, None)` reads, `rw(reg, Some(v))` writes): a write narrower than the dwords
    /// it touches merges into what they hold.
    fn dword_access(data: &mut [u8], len: usize, at: u64, is_write: bool, mut rw: impl FnMut(u64, Option<u32>) -> u32) {
        let first = at & !3;
        let dwords = (at + len as u64).div_ceil(4) - first / 4;
        let skip = (at - first) as usize;
        let mut bytes = [0u8; 16];
        if !is_write || skip != 0 || len % 4 != 0 {
            for k in 0..dwords {
                bytes[4 * k as usize..][..4].copy_from_slice(&rw(first + 4 * k, None).to_le_bytes());
            }
        }
        if !is_write {
            data[..len].copy_from_slice(&bytes[skip..skip + len]);
            return;
        }
        bytes[skip..skip + len].copy_from_slice(&data[..len]);
        for k in 0..dwords {
            let b = &bytes[4 * k as usize..];
            rw(first + 4 * k, Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]])));
        }
    }

    /// The mock NIC in a running machine. Every guest access is served in its own exit, under
    /// the device's lock; frames from the network come in on the bridge's threads under the
    /// same lock.
    pub struct MockNic {
        model: Mutex<MockR8125>,
        ram: GuestRam,
        irq: Msi,
        /// The model's time counts from here.
        started: std::time::Instant,
    }

    impl MockNic {
        /// The NIC's page of the ECAM window.
        pub const ECAM_PAGE: u64 = ECAM_PHYS + ecam_offset(0, DEVFN.0, DEVFN.1, DEVFN.2);

        /// `link_delay_ms`: how long the PHY negotiates before its link is up (0: no time).
        /// With a delay somebody must call `tick` now and then.
        pub fn new(mac: [u8; 6], ram: GuestRam, vm_fd: i32, link_delay_ms: u64) -> Self {
            let mut model = MockR8125::new(mac);
            model.set_negotiation_ns(link_delay_ms.saturating_mul(1_000_000));
            Self { model: Mutex::new(model), ram, irq: Msi { vm_fd }, started: std::time::Instant::now() }
        }

        /// The model under its lock, told what time it is.
        fn model(&self) -> MutexGuard<'_, MockR8125> {
            let mut model = self.model.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            model.tick(self.started.elapsed().as_nanos() as u64, &self.irq);
            model
        }

        /// Lets time pass in the model: a negotiation that ended raises the link interrupt.
        pub fn tick(&self) {
            drop(self.model());
        }

        /// One guest access in the NIC's windows; false when `addr` is in none of them. Frames
        /// a write made the chip transmit are appended to `sent`.
        pub fn mmio(&self, addr: u64, is_write: bool, data: &mut [u8], sent: &mut Vec<Vec<u8>>) -> bool {
            let len = data.len().min(8);
            let within = |base: u64, size: u64| addr.checked_sub(base).filter(|&off| off < size);
            if let Some(off) = within(BAR2_PHYS, BAR2_LEN) {
                let mut nic = self.model();
                if is_write {
                    let mut le = [0u8; 8];
                    le[..len].copy_from_slice(&data[..len]);
                    nic.bar2_write(off as u32, len, u64::from_le_bytes(le), &self.ram, &self.irq, sent);
                } else {
                    data[..len].copy_from_slice(&nic.bar2_read(off as u32, len).to_le_bytes()[..len]);
                }
            } else if let Some(off) = within(BAR4_PHYS, BAR4_LEN) {
                let mut nic = self.model();
                dword_access(data, len, off, is_write, |at, value| match value {
                    None => nic.bar4_read32(at as u32),
                    Some(v) => {
                        nic.bar4_write32(at as u32, v, &self.irq);
                        0
                    }
                });
            } else if let Some(off) = within(Self::ECAM_PAGE, 0x1000) {
                let mut nic = self.model();
                dword_access(data, len, off, is_write, |at, value| match value {
                    None => nic.cfg_read32(at as u16),
                    Some(v) => {
                        nic.cfg_write32(at as u16, v, &self.irq);
                        0
                    }
                });
            } else {
                return false;
            }
            true
        }

        /// One frame from the network for the guest.
        pub fn deliver(&self, frame: Vec<u8>) {
            self.model().deliver(frame, &self.ram, &self.irq);
        }

        pub fn stats(&self) -> Stats {
            self.model().stats
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::abi::NET_GUEST_MAC;
    use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
    use makepad_os_core::hal::HalError;
    use makepad_os_core::pci::{describe, ConfigAccess, PciAddr, PciBar, MSIX_ENTRY_ADDR_LO, MSIX_ENTRY_DATA, MSIX_ENTRY_VECTOR_CTRL, PCI_BAR_64BIT, PCI_BAR_IO, PCI_COMMAND};
    use std::cell::{Cell, RefCell};

    const RAM_BASE: u64 = 0x10_0000;
    const MSI_ADDR: u32 = 0xFEE0_0000;
    const MSI_DATA: u32 = 0x41;
    const PEER_MAC: [u8; 6] = makepad_os_core::abi::NET_HOST_MAC;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum PhyFault {
        FirstRead,
        FirstWrite,
        LostWriteAck,
        Stuck,
    }

    /// The machine around the model: 2 MiB of guest memory, the interrupt messages raised, the
    /// frames sent, and a frame to slip in at the driver's next look at the status register.
    struct Bench {
        nic: RefCell<MockR8125>,
        ram: RefCell<Vec<u8>>,
        msis: RefCell<Vec<(u64, u32)>>,
        sent: RefCell<Vec<Vec<u8>>>,
        at_status_read: RefCell<Option<Vec<u8>>>,
        phy_fault: Cell<Option<PhyFault>>,
        phy_writes: Cell<u32>,
        dma_next: Cell<u64>,
        now: Cell<u64>,
    }

    impl GuestMem for Bench {
        fn read(&self, gpa: u64, dst: &mut [u8]) -> bool {
            let ram = self.ram.borrow();
            let span = gpa.checked_sub(RAM_BASE).and_then(|at| ram.get(at as usize..)?.get(..dst.len()));
            span.map(|bytes| dst.copy_from_slice(bytes)).is_some()
        }
        fn write(&self, gpa: u64, src: &[u8]) -> bool {
            let mut ram = self.ram.borrow_mut();
            let span = gpa.checked_sub(RAM_BASE).and_then(|at| ram.get_mut(at as usize..)?.get_mut(..src.len()));
            span.map(|bytes| bytes.copy_from_slice(src)).is_some()
        }
    }

    impl MsiSink for Bench {
        fn msi(&self, addr: u64, data: u32) {
            self.msis.borrow_mut().push((addr, data));
        }
    }

    impl ConfigAccess for Bench {
        fn read32(&self, offset: u16) -> u32 {
            self.nic.borrow().cfg_read32(offset)
        }
        fn write32(&self, offset: u16, value: u32) {
            self.nic.borrow_mut().cfg_write32(offset, value, self)
        }
    }

    impl Bench {
        fn new() -> Self {
            Self {
                nic: RefCell::new(MockR8125::new(NET_GUEST_MAC)),
                ram: RefCell::new(vec![0u8; 2 << 20]),
                msis: RefCell::new(Vec::new()),
                sent: RefCell::new(Vec::new()),
                at_status_read: RefCell::new(None),
                phy_fault: Cell::new(None),
                phy_writes: Cell::new(0),
                dma_next: Cell::new(RAM_BASE),
                now: Cell::new(0),
            }
        }

        /// What the kernel's PCI code does before a driver starts: memory decoding and bus
        /// mastering on, message 0 pointed at a vector and unmasked, MSI-X enabled.
        fn powered() -> Self {
            let bench = Self::new();
            bench.write16(PCI_COMMAND, PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER);
            bench.msix_write(MSIX_ENTRY_ADDR_LO, MSI_ADDR);
            bench.msix_write(MSIX_ENTRY_DATA, MSI_DATA);
            bench.msix_write(MSIX_ENTRY_VECTOR_CTRL, 0);
            bench.write16(CAP_MSIX as u16 + 2, MSIX_CTRL_ENABLE);
            bench
        }

        fn msix_write(&self, off: u32, value: u32) {
            self.nic.borrow_mut().bar4_write32(off, value, self)
        }

        fn deliver(&self, frame: &[u8]) {
            self.nic.borrow_mut().deliver(frame.to_vec(), self, self)
        }

        fn status(&self) -> u32 {
            self.nic.borrow().bar2_read(reg::INTR_STATUS, 4) as u32
        }

        fn msi_count(&self) -> usize {
            self.msis.borrow().len()
        }

        fn start(&self) -> Nic<&Bench, Buf<'_>> {
            Nic::start(self, &mut Dma(self), &self).expect("the driver starts on the mock")
        }
    }

    impl Mmio for &Bench {
        fn r8(&self, off: u32) -> u8 {
            self.nic.borrow().bar2_read(off, 1) as u8
        }
        fn r16(&self, off: u32) -> u16 {
            self.nic.borrow().bar2_read(off, 2) as u16
        }
        fn r32(&self, off: u32) -> u32 {
            if off == reg::INTR_STATUS {
                if let Some(frame) = self.at_status_read.borrow_mut().take() {
                    self.deliver(&frame);
                }
            }
            self.nic.borrow().bar2_read(off, 4) as u32
        }
        fn w8(&self, off: u32, v: u8) {
            self.nic.borrow_mut().bar2_write(off, 1, u64::from(v), *self, *self, &mut self.sent.borrow_mut())
        }
        fn w16(&self, off: u32, v: u16) {
            self.nic.borrow_mut().bar2_write(off, 2, u64::from(v), *self, *self, &mut self.sent.borrow_mut())
        }
        fn w32(&self, off: u32, v: u32) {
            if off == reg::GPHY_OCP {
                let write = v & OCP_FLAG != 0;
                if write {
                    self.phy_writes.set(self.phy_writes.get() + 1);
                }
                if let Some(fault) = self.phy_fault.get() {
                    let fail = match fault {
                        PhyFault::FirstRead => !write,
                        PhyFault::FirstWrite | PhyFault::LostWriteAck => write,
                        PhyFault::Stuck => true,
                    };
                    if fail {
                        if fault != PhyFault::Stuck {
                            self.phy_fault.set(None);
                        }
                        let mut chip = self.nic.borrow_mut();
                        if fault == PhyFault::LostWriteAck {
                            chip.with_link_watch(|chip| chip.phy_access(v));
                        }
                        // Leave the request pending until the next access.
                        chip.gphy_ocp = v;
                        return;
                    }
                }
            }
            self.nic.borrow_mut().bar2_write(off, 4, u64::from(v), *self, *self, &mut self.sent.borrow_mut())
        }
    }

    /// A span of the bench's guest memory, as the driver's DMA buffer.
    struct Buf<'a> {
        bench: &'a Bench,
        bus: u64,
        len: usize,
    }

    impl DmaMem for Buf<'_> {
        fn bus(&self) -> u64 {
            self.bus
        }
        fn len(&self) -> usize {
            self.len
        }
        fn read(&self, off: usize, dst: &mut [u8]) {
            assert!(off + dst.len() <= self.len && GuestMem::read(self.bench, self.bus + off as u64, dst), "a DMA read outside the buffer");
        }
        fn write(&self, off: usize, src: &[u8]) {
            assert!(off + src.len() <= self.len && GuestMem::write(self.bench, self.bus + off as u64, src), "a DMA write outside the buffer");
        }
        fn r32(&self, off: usize) -> u32 {
            let mut le = [0u8; 4];
            self.read(off, &mut le);
            u32::from_le_bytes(le)
        }
        fn w32(&self, off: usize, v: u32) {
            self.write(off, &v.to_le_bytes())
        }
        fn r64(&self, off: usize) -> u64 {
            let mut le = [0u8; 8];
            self.read(off, &mut le);
            u64::from_le_bytes(le)
        }
        fn w64(&self, off: usize, v: u64) {
            self.write(off, &v.to_le_bytes())
        }
    }

    struct Dma<'a>(&'a Bench);

    impl<'a> DmaAlloc for Dma<'a> {
        type Buf = Buf<'a>;
        fn alloc(&mut self, bytes: usize, _below_4g: bool) -> Result<Buf<'a>, HalError> {
            let bus = self.0.dma_next.get();
            self.0.dma_next.set(bus + bytes.next_multiple_of(4096) as u64);
            Ok(Buf { bench: self.0, bus, len: bytes })
        }
        fn free(&mut self, _buf: Buf<'a>) {}
    }

    /// Time passes only as the driver looks at it or waits.
    impl Clock for &Bench {
        fn now_ns(&self) -> u64 {
            self.now.set(self.now.get() + 1_000);
            self.now.get()
        }
        fn wait(&self, ns: u64) {
            self.now.set(self.now.get() + ns);
        }
    }

    /// Frame `i` of a series from `src` to `dst`: its length walks from the 14-byte header
    /// alone up to the 1514-byte maximum, its bytes depend on `i` and their place.
    fn frame(i: usize, dst: [u8; 6], src: [u8; 6]) -> Vec<u8> {
        let len = 14 + (i * 61) % 1501;
        let mut f: Vec<u8> = (0..len).map(|at| (at * 7 + i * 13) as u8).collect();
        f[0..6].copy_from_slice(&dst);
        f[6..12].copy_from_slice(&src);
        f
    }

    fn padded(mut f: Vec<u8>) -> Vec<u8> {
        f.resize(f.len().max(60), 0);
        f
    }

    #[test]
    fn mock_r8125_config_space_bars_and_msix_ok() {
        let bench = Bench::new();
        // The kernel's own probe reads the function.
        let d = describe(&bench, PciAddr::new(0, DEVFN.0, DEVFN.1, DEVFN.2));
        assert_eq!((d.vendor_id, d.device_id, d.class, d.subclass, d.prog_if), (0x10EC, 0x8125, 0x02, 0x00, 0x00), "an Ethernet controller of this vendor and device");
        assert_eq!((d.bars[0].size, d.bars[0].flags), (0x100, PCI_BAR_IO), "BAR0: 256 I/O ports");
        assert_eq!(d.bars[2], PciBar { phys: BAR2_PHYS, size: BAR2_LEN, flags: PCI_BAR_64BIT, _pad: 0 }, "BAR2: 64 KiB of 64-bit memory where the firmware put it");
        assert_eq!(d.bars[4], PciBar { phys: BAR4_PHYS, size: BAR4_LEN, flags: PCI_BAR_64BIT, _pad: 0 }, "BAR4: 16 KiB of 64-bit memory");
        assert_eq!((d.bars[1].size, d.bars[3].size, d.bars[5].size), (0, 0, 0), "the other slots are empty or upper halves");
        assert_eq!((bench.read32(0x18), bench.read32(0x20)), (BAR2_PHYS as u32 | 4, BAR4_PHYS as u32 | 4), "sizing put the BARs back");
        assert_eq!((d.msi_cap, d.msix_cap, d.msix_table_size), (0, CAP_MSIX as u8, MSIX_ENTRIES as u16), "MSI-X with 32 messages, no plain MSI");
        assert_eq!((d.msix_table_bir, d.msix_table_offset, d.msix_pba_bir, d.msix_pba_offset), (4, 0, 4, MSIX_PBA_OFFSET), "table and pending bits in BAR4");

        // Nothing answers in the BARs until memory decoding is on.
        assert_eq!((&bench).r32(reg::TX_CONFIG), u32::MAX, "BAR2 does not decode yet");
        bench.msix_write(MSIX_ENTRY_DATA, MSI_DATA);
        bench.write16(PCI_COMMAND, PCI_CMD_MEM_SPACE);
        assert_eq!(xid(&&bench), MOCK_XID, "with decoding on, the chip names itself");
        assert_eq!(bench.nic.borrow().bar4_read32(MSIX_ENTRY_DATA), 0, "the write before decoding was dropped");
        assert_eq!(bench.nic.borrow().bar4_read32(MSIX_ENTRY_VECTOR_CTRL), MSIX_ENTRY_CTRL_MASKED, "every message starts masked");

        // An interrupt condition while the message cannot go out is owed, and paid once when
        // the last obstacle goes: the entry's mask, MSI-X enable, the function mask, bus
        // mastering.
        bench.msix_write(MSIX_ENTRY_ADDR_LO, MSI_ADDR);
        bench.msix_write(MSIX_ENTRY_DATA, MSI_DATA);
        (&bench).w32(reg::INTR_MASK, INTR_ENABLED);
        bench.nic.borrow_mut().set_link(false, 0, &bench); // the PHY is still powered down: no change
        assert_eq!((bench.status(), bench.msi_count()), (0, 0), "a cable pulled from a sleeping PHY changes nothing");
        (&bench).w32(reg::GPHY_OCP, OCP_FLAG | OCP_BMCR << 15 | u32::from(BMCR_AUTONEG_ENABLE));
        bench.nic.borrow_mut().set_link(true, 2500, &bench);
        assert_eq!(bench.status(), INTR_LINK_CHG, "the link came up");
        assert_eq!((bench.msi_count(), bench.nic.borrow().bar4_read32(MSIX_PBA_OFFSET)), (0, 1), "the message is owed, not sent");
        bench.msix_write(MSIX_ENTRY_VECTOR_CTRL, 0);
        bench.write16(CAP_MSIX as u16 + 2, MSIX_CTRL_ENABLE | MSIX_CTRL_FUNCTION_MASK);
        bench.write16(CAP_MSIX as u16 + 2, MSIX_CTRL_ENABLE);
        assert_eq!(bench.msi_count(), 0, "without bus mastering the chip cannot send its message");
        bench.write16(PCI_COMMAND, PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER);
        assert_eq!(*bench.msis.borrow(), [(u64::from(MSI_ADDR), MSI_DATA)], "one message, to the address and with the data the entry holds");
        assert_eq!(bench.nic.borrow().bar4_read32(MSIX_PBA_OFFSET), 0, "nothing is owed any more");
        assert_eq!(bench.read16(CAP_MSIX as u16 + 2), MSIX_CTRL_ENABLE | (MSIX_ENTRIES as u16 - 1), "the control word keeps the table size");
    }

    #[test]
    fn mock_r8125_driver_tx_rx_roundtrip_256_frames_wraps_ring() {
        let bench = Bench::powered();
        let mut nic = bench.start();
        assert_eq!(nic.mac(), NET_GUEST_MAC);
        let mut out = [0u8; 2048];
        // Three turns of both rings: every frame goes out, comes back from the peer with the
        // addresses swapped, and is received byte for byte.
        for i in 0..3 * RING_LEN {
            let request = frame(i, PEER_MAC, NET_GUEST_MAC);
            assert!(nic.send(&request), "frame {i} is taken");
            let on_wire = bench.sent.borrow_mut().pop().unwrap_or_else(|| panic!("frame {i} did not leave the chip"));
            assert_eq!(on_wire, padded(request.clone()), "frame {i} is on the wire as sent, padded to 60 bytes");
            assert!(nic.tx_idle(), "the chip gave descriptor {i} back");

            let reply = frame(i, NET_GUEST_MAC, PEER_MAC);
            bench.deliver(&reply);
            let len = nic.recv(&mut out).unwrap_or_else(|| panic!("reply {i} was not received"));
            assert_eq!(out[..len], padded(reply)[..], "reply {i} arrives whole, without its check sequence");
            assert_eq!(nic.recv(&mut out), None, "one reply, one frame");
        }
        let stats = bench.nic.borrow().stats;
        assert_eq!((stats.tx_frames, stats.rx_frames, stats.rx_dropped, nic.rx_bad()), (768, 768, 0, 0), "768 frames each way, none lost");
        assert_eq!(bench.status(), 0, "the last empty look acknowledged everything");

        // The receiver takes its own address and broadcast, and nobody else's frames.
        bench.deliver(&frame(1, [0x02, 0, 0, 0, 0, 0x99], PEER_MAC));
        assert_eq!((nic.recv(&mut out), bench.nic.borrow().stats.rx_dropped), (None, 1), "a frame for another station is filtered out");
        bench.deliver(&frame(2, [0xFF; 6], PEER_MAC));
        assert_eq!(nic.recv(&mut out).map(|len| out[..6] == [0xFF; 6] && len == 60.max(14 + 122)), Some(true), "a broadcast frame is taken");

        // A stopped chip sends nothing, takes nothing and stays silent.
        let before = (bench.msi_count(), bench.sent.borrow().len());
        nic.stop(&&bench).expect("r8125 stop");
        assert!(!nic.send(&frame(3, PEER_MAC, NET_GUEST_MAC)) || bench.sent.borrow().len() == before.1, "nothing leaves a stopped chip");
        bench.deliver(&frame(4, NET_GUEST_MAC, PEER_MAC));
        let got = nic.recv(&mut out);
        assert_eq!((bench.msi_count(), bench.sent.borrow().len(), got), (before.0, before.1, None), "no interrupt, no frame out, no frame in");
        assert_eq!(((&bench).r8(reg::CHIP_CMD), (&bench).r32(reg::INTR_MASK), (&bench).r32(reg::RDSAR_LO)), (0, 0, 0), "both directions off, mask empty, ring forgotten");
    }

    #[test]
    fn mock_r8125_rx_ring_full_sets_unavailable_and_recovers() {
        let bench = Bench::powered();
        let mut nic = bench.start();
        let mut out = [0u8; 2048];
        assert_eq!(nic.recv(&mut out), None, "nothing yet; the start-up status is acknowledged");
        let burst = RING_LEN + 44;
        for i in 0..burst {
            bench.deliver(&frame(i, NET_GUEST_MAC, PEER_MAC));
        }
        assert_eq!(bench.status(), INTR_RX_OK | INTR_RX_DESC_UNAVAIL, "the ring is full and the chip says so");
        assert_eq!((bench.nic.borrow().stats.rx_frames, bench.nic.borrow().backlog.len()), (RING_LEN as u64, 44), "256 frames are in the ring, 44 wait in the chip");
        let messages = bench.msi_count();

        // The driver empties the ring; the frames that waited follow, in order, none lost.
        for i in 0..burst {
            let len = nic.recv(&mut out).unwrap_or_else(|| panic!("frame {i} of the burst was lost"));
            assert_eq!(out[..len], padded(frame(i, NET_GUEST_MAC, PEER_MAC))[..], "frame {i} of the burst, in order");
        }
        assert_eq!(nic.recv(&mut out), None, "the burst is through");
        assert_ne!(nic.take_events() & INTR_RX_DESC_UNAVAIL, 0, "the driver saw that the ring had run full");
        assert_eq!((bench.status(), bench.nic.borrow().backlog.len(), bench.nic.borrow().stats.rx_dropped, nic.rx_bad()), (0, 0, 0, 0), "recovered: nothing pending, waiting, dropped or bad");
        assert!(bench.msi_count() > messages, "the frames that went in after the ring was emptied raised the interrupt again");

        // And the next frame is an ordinary one again.
        let messages = bench.msi_count();
        bench.deliver(&frame(7, NET_GUEST_MAC, PEER_MAC));
        assert_eq!((bench.msi_count(), bench.status()), (messages + 1, INTR_RX_OK), "one frame, one interrupt");
        assert_eq!(nic.recv(&mut out).map(|len| out[..len] == padded(frame(7, NET_GUEST_MAC, PEER_MAC))[..]), Some(true));
    }

    #[test]
    fn mock_r8125_status_ack_then_recheck_loses_no_frame() {
        let bench = Bench::powered();
        let mut nic = bench.start();
        let mut out = [0u8; 2048];
        assert_eq!(nic.recv(&mut out), None, "nothing yet; the start-up status is acknowledged");
        assert_eq!(bench.status(), 0);

        // A sent frame leaves its status bit standing: the interrupt line is up from here on,
        // so a frame that arrives now raises no interrupt of its own.
        assert!(nic.send(&frame(0, PEER_MAC, NET_GUEST_MAC)));
        let messages = bench.msi_count();
        assert_eq!(bench.status(), INTR_TX_OK, "the transmit left its status bit");

        // The frame arrives after the driver found the ring empty and before it acknowledges:
        // slipped in at the driver's read of the status register.
        let late = frame(1, NET_GUEST_MAC, PEER_MAC);
        *bench.at_status_read.borrow_mut() = Some(late.clone());
        let got = nic.recv(&mut out);
        assert_eq!(bench.msi_count(), messages, "the late frame raised no interrupt: the line was already up");
        assert_eq!(got.map(|len| out[..len] == padded(late)[..]), Some(true), "the look after the acknowledgement finds the late frame in the same call");
        assert_eq!(bench.status(), 0, "the acknowledgement cleared the bits that came in between, too");

        // The register is empty, so the next frame raises the interrupt again.
        assert_eq!(nic.recv(&mut out), None);
        bench.deliver(&frame(2, NET_GUEST_MAC, PEER_MAC));
        assert_eq!(bench.msi_count(), messages + 1, "a frame after the acknowledgement is announced");
        assert_eq!(nic.recv(&mut out).map(|len| out[..len] == padded(frame(2, NET_GUEST_MAC, PEER_MAC))[..]), Some(true));

        // A fragment and a frame the chip marked bad are skipped and counted; the good frame
        // behind them is the one returned, and their descriptors are the chip's again.
        for (i, spoil) in [(3, LAST_FRAG), (4, 0)] {
            let slot = bench.nic.borrow().rx_idx;
            bench.deliver(&frame(i, NET_GUEST_MAC, PEER_MAC));
            let at = (&bench).r32(reg::RDSAR_LO) as u64 + slot * DESC_LEN as u64;
            let mut word = [0u8; 4];
            assert!(GuestMem::read(&bench, at, &mut word));
            let spoiled = if spoil != 0 { u32::from_le_bytes(word) & !spoil } else { u32::from_le_bytes(word) | RX_RES };
            assert!(GuestMem::write(&bench, at, &spoiled.to_le_bytes()));
        }
        bench.deliver(&frame(5, NET_GUEST_MAC, PEER_MAC));
        assert_eq!(nic.recv(&mut out).map(|len| out[..len] == padded(frame(5, NET_GUEST_MAC, PEER_MAC))[..]), Some(true), "the good frame behind two bad ones");
        assert_eq!((nic.rx_bad(), nic.recv(&mut out)), (2, None), "both bad frames were counted");
        bench.deliver(&frame(6, NET_GUEST_MAC, PEER_MAC));
        assert_eq!(nic.recv(&mut out).map(|len| out[..len] == padded(frame(6, NET_GUEST_MAC, PEER_MAC))[..]), Some(true), "the ring goes on after them");
    }

    #[test]
    fn r8125_phy_recovers_a_missed_wake_without_restarting_negotiation() {
        for (fault, writes) in [(PhyFault::FirstRead, 1), (PhyFault::FirstWrite, 2), (PhyFault::LostWriteAck, 1)] {
            let bench = Bench::powered();
            bench.phy_fault.set(Some(fault));
            let nic = bench.start();
            assert_eq!(nic.phy_setup(), PhySetup { bmcr: Some(BMCR_AUTONEG_ENABLE), advertisement: Some(ADV_2500_FULL), timeouts: 1 });
            assert_eq!(nic.link(), Link { up: true, mbps: 2500, full_duplex: true });
            assert_eq!(bench.phy_writes.get(), writes);
            let stats = bench.nic.borrow().stats;
            assert_eq!((stats.autoneg_restarts, stats.link_changes), (0, 1));
        }
    }

    #[test]
    fn r8125_unresponsive_phy_is_reported_without_waiting_for_link() {
        let bench = Bench::powered();
        bench.phy_fault.set(Some(PhyFault::Stuck));
        let nic = bench.start();
        assert_eq!(nic.phy_setup(), PhySetup { bmcr: None, advertisement: None, timeouts: 3 });
        assert_eq!(nic.link(), Link::default());
        assert_eq!(bench.phy_writes.get(), 0);
        assert!(bench.now.get() < 100_000_000);
        assert_eq!(bench.nic.borrow().phy[(OCP_BMCR / 2) as usize], BMCR_AUTONEG_ENABLE | BMCR_POWER_DOWN);
    }

    #[test]
    fn mock_r8125_link_change_reported() {
        let bench = Bench::powered();
        assert_eq!((&bench).r16(reg::PHY_STATUS), 0, "the PHY is powered down before the driver starts");
        let mut nic = bench.start();
        assert_eq!(nic.link(), Link { up: true, mbps: 2500, full_duplex: true }, "the driver woke the PHY and offered 2.5 Gb/s");
        assert!(bench.now.get() < 1_000_000_000, "a link that is there costs no wait");
        assert_eq!(bench.nic.borrow().stats.autoneg_restarts, 0, "and no new negotiation");
        let mut out = [0u8; 64];
        assert_eq!(nic.recv(&mut out), None);
        assert_eq!(nic.take_events() & INTR_LINK_CHG, INTR_LINK_CHG, "the link coming up at start was reported");

        for cable in [0, 1000, 100, 2500] {
            let link = Link { up: cable != 0, mbps: cable, full_duplex: cable != 0 };
            let messages = bench.msi_count();
            bench.nic.borrow_mut().set_link(link.up, cable, &bench);
            assert_eq!(bench.msi_count(), messages + 1, "a change to {link:?} raises the interrupt");
            assert_eq!((nic.recv(&mut out), nic.take_events()), (None, INTR_LINK_CHG), "the driver acknowledges it and reports a link change");
            assert_eq!(nic.link(), link, "and reads the new link");
        }

        // A PHY whose 2.5 Gb/s offer was taken away: the driver puts it back and negotiates
        // once more, since an offer counts only in the negotiation that makes it.
        let slow = Bench::powered();
        (&slow).w32(reg::GPHY_OCP, OCP_FLAG | OCP_ADV_2500 << 15);
        let nic = slow.start();
        assert_eq!((slow.nic.borrow().stats.autoneg_restarts, nic.link()), (1, Link { up: true, mbps: 2500, full_duplex: true }), "one new negotiation for the offer the driver added");

        // A PHY with negotiation switched off: the driver switches it on and starts it.
        let forced = Bench::powered();
        (&forced).w32(reg::GPHY_OCP, OCP_FLAG | OCP_BMCR << 15 | u32::from(BMCR_POWER_DOWN));
        let nic = forced.start();
        (&forced).w32(reg::GPHY_OCP, OCP_BMCR << 15);
        assert_eq!((&forced).r32(reg::GPHY_OCP) as u16, BMCR_AUTONEG_ENABLE, "awake, negotiating, the restart bit cleared itself");
        assert_eq!((forced.nic.borrow().stats.autoneg_restarts, nic.link().up), (1, true), "one negotiation started where none would run");
    }

    #[test]
    fn r8125_start_returns_without_link_and_reports_link_change() {
        // A PHY that needs 2.8 s to negotiate, as on a cable: longer than a boot may wait.
        const NEGOTIATION_NS: u64 = 2_800_000_000;
        let up = Link { up: true, mbps: 2500, full_duplex: true };
        let bench = Bench::powered();
        bench.nic.borrow_mut().set_negotiation_ns(NEGOTIATION_NS);
        let mut nic = bench.start();
        assert!(bench.now.get() < 100_000_000, "start does not wait for the link: {} ns on the driver's clock", bench.now.get());
        assert_eq!(nic.link(), Link::default(), "the driver is up without a link");
        assert_eq!(bench.nic.borrow().stats.autoneg_restarts, 0, "the negotiation the PHY began on waking is left alone");
        assert_eq!((&bench).r32(reg::INTR_MASK) & INTR_LINK_CHG, INTR_LINK_CHG, "the link interrupt is enabled");
        let mut out = [0u8; 2048];
        assert_eq!((nic.recv(&mut out), nic.take_events() & INTR_LINK_CHG), (None, 0), "no link change so far");
        // Without a link no frame crosses, either way: the chip takes the driver's frame and
        // it goes nowhere, and one from the network never reaches the ring.
        assert!(nic.send(&frame(0, PEER_MAC, NET_GUEST_MAC)), "the driver may send before the link is up");
        bench.deliver(&frame(0, NET_GUEST_MAC, PEER_MAC));
        let arrived = nic.recv(&mut out);
        assert_eq!((bench.sent.borrow().len(), arrived, bench.nic.borrow().stats.no_link), (0, None, 2), "both frames were lost on the link that is down");
        nic.take_events(); // the chip still said it was done with the frame

        // Until the negotiation ends nothing happens; when it does, the chip says so by its
        // interrupt, and the driver reports the change and reads the link.
        let messages = bench.msi_count();
        bench.nic.borrow_mut().tick(NEGOTIATION_NS - 1, &bench);
        assert_eq!((bench.msi_count(), nic.link()), (messages, Link::default()), "one nanosecond early there is no link and no interrupt");
        bench.nic.borrow_mut().tick(NEGOTIATION_NS, &bench);
        assert_eq!(bench.msi_count(), messages + 1, "the link coming up raises the interrupt");
        assert_eq!((nic.recv(&mut out), nic.take_events()), (None, INTR_LINK_CHG), "the driver acknowledges it and reports a link change");
        assert_eq!(nic.link(), up, "and reads the link: 2.5 Gb/s");
        let stats = bench.nic.borrow().stats;
        assert_eq!((stats.autoneg_restarts, stats.link_changes), (0, 1), "one negotiation, never restarted; one change");
        // Frames flow as on a link that was there from the start.
        assert!(nic.send(&frame(1, PEER_MAC, NET_GUEST_MAC)) && bench.sent.borrow().len() == 1, "a frame leaves over the new link");
        bench.deliver(&frame(2, NET_GUEST_MAC, PEER_MAC));
        assert_eq!(nic.recv(&mut out).map(|len| out[..len] == padded(frame(2, NET_GUEST_MAC, PEER_MAC))[..]), Some(true), "and one arrives");

        // A machine without a cable: start is as quick, starts no negotiation, and the cable
        // plugged in later is an event like any other.
        let dark = Bench::powered();
        dark.nic.borrow_mut().set_link(false, 0, &dark);
        let mut nic = dark.start();
        assert!(dark.now.get() < 100_000_000, "no cable costs no wait either: {} ns", dark.now.get());
        assert_eq!((dark.nic.borrow().stats.autoneg_restarts, nic.link()), (0, Link::default()), "the driver is up without a link and restarted nothing");
        assert_eq!(nic.recv(&mut out), None);
        nic.take_events();
        dark.nic.borrow_mut().set_link(true, 2500, &dark);
        assert_eq!((nic.recv(&mut out), nic.take_events()), (None, INTR_LINK_CHG), "the cable plugged in later is reported");
        assert_eq!(nic.link(), up, "and gives the link");
    }

    #[test]
    fn mock_r8125_no_dma_with_receiver_off_or_bus_master_off() {
        let bench = Bench::powered();
        let mut nic = bench.start();
        let mut out = [0u8; 2048];
        assert_eq!(nic.recv(&mut out), None, "nothing yet; the start-up status is acknowledged");
        let incoming = |i: usize| frame(i, NET_GUEST_MAC, PEER_MAC);
        let counts = |bench: &Bench| {
            let s = bench.nic.borrow().stats;
            (s.rx_frames, s.dma_writes, s.dma_writes_while_off)
        };
        // The ring is full and 20 frames wait in the chip; the driver takes 10 frames out,
        // which hands 10 descriptors back without a register access.
        for i in 0..RING_LEN + 20 {
            bench.deliver(&incoming(i));
        }
        for i in 0..10 {
            assert_eq!(nic.recv(&mut out).map(|len| out[..len] == padded(incoming(i))[..]), Some(true), "frame {i} of the burst");
        }
        assert_eq!(bench.nic.borrow().backlog.len(), 20, "20 frames wait, 10 descriptors are free");

        // The receiver goes off (the transmitter stays on). Whatever register is written and
        // whatever arrives, the chip puts nothing into memory.
        let (ram, before) = (bench.ram.borrow().clone(), counts(&bench));
        (&bench).w8(reg::CHIP_CMD, CMD_TX_ENABLE);
        (&bench).w32(reg::INTR_STATUS, u32::MAX);
        (&bench).w32(reg::INTR_MASK, INTR_RX_OK | INTR_LINK_CHG);
        bench.deliver(&incoming(900));
        assert!(*bench.ram.borrow() == ram, "with the receiver off no byte of guest memory changed");
        assert_eq!((counts(&bench), bench.nic.borrow().stats.rx_while_off), (before, 1), "no frame went in, no write was made, and the frame that arrived was dropped");
        // On again: the frames that waited go into the descriptors that were free.
        (&bench).w8(reg::CHIP_CMD, CMD_RX_ENABLE | CMD_TX_ENABLE);
        assert_eq!((counts(&bench).0, bench.nic.borrow().backlog.len()), (before.0 + 10, 10), "10 waiting frames went in once the receiver was on");

        // Bus mastering goes off with both directions on: again nothing is written, in
        // either direction.
        for i in 10..15 {
            assert_eq!(nic.recv(&mut out).map(|len| out[..len] == padded(incoming(i))[..]), Some(true), "frame {i} of the burst");
        }
        bench.write16(PCI_COMMAND, PCI_CMD_MEM_SPACE);
        let (ram, before) = (bench.ram.borrow().clone(), counts(&bench));
        (&bench).w32(reg::INTR_MASK, INTR_ENABLED);
        bench.deliver(&incoming(901));
        assert!(*bench.ram.borrow() == ram, "without bus mastering no byte of guest memory changed");
        assert!(nic.send(&frame(902, PEER_MAC, NET_GUEST_MAC)), "the driver queues a frame");
        assert_eq!((counts(&bench), bench.sent.borrow().len(), bench.nic.borrow().stats.rx_while_off), (before, 0, 2), "nothing was received, sent or written; the frame that arrived was dropped");

        // Bus mastering is back and the ring fills up again; frames still wait in the chip.
        // The driver stops it: from then on nothing is written, whatever arrives and whatever
        // register is touched.
        bench.write16(PCI_COMMAND, PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER);
        (&bench).w32(reg::INTR_MASK, INTR_ENABLED);
        assert!(bench.nic.borrow().backlog.len() > 0, "frames wait in the chip as it is stopped");
        nic.stop(&&bench).expect("r8125 stop");
        let (ram, before) = (bench.ram.borrow().clone(), counts(&bench));
        bench.deliver(&incoming(903));
        (&bench).w32(reg::INTR_STATUS, u32::MAX);
        (&bench).w16(reg::TX_POLL, TX_POLL_QUEUE0);
        assert!(*bench.ram.borrow() == ram, "a stopped chip wrote nothing into guest memory");
        assert_eq!((counts(&bench), bench.nic.borrow().stats.rx_while_off), (before, 3), "not one write after the stop");
        let stats = bench.nic.borrow().stats;
        assert!(stats.dma_writes > 0 && stats.dma_writes_while_off == 0, "{} writes in all, none while the chip was off", stats.dma_writes);
    }
}
