//! Realtek RTL8125, RTL8126 and RTL8127 Ethernet over `drv::{Mmio, DmaAlloc, Clock}`.
//!
//! Raw Ethernet frames in and out, nothing more. The registers are the 64 KiB block behind
//! BAR2; the device's one interrupt message is routed by the kernel, whose handler only counts
//! and wakes, so the status register is acknowledged here, in `recv`.
//!
//! All memory is the driver's own, taken once in `start`: a transmit and a receive ring of
//! `RING_LEN` descriptors and one `BUF_LEN` buffer per descriptor. A descriptor's buffer
//! address never changes; only its first word passes between the driver and the device.
//!
//! Cost per frame: one copy (at most 1514 bytes) and, for a send, one doorbell write. `send`
//! and `recv` never allocate or wait. A `recv` that finds the ring empty costs one register
//! read, and one write when the status held anything.
//!
//! The PHY runs on its power-on tables: no vendor patch is loaded, and nothing here ever
//! writes the EEPROM or the efuse.
#![forbid(unsafe_code)]

use crate::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use crate::hal::HalError;
use crate::net_proto::{NetDevice, NetLink, ETH_MAX_FRAME, ETH_MIN_FRAME};
use core::mem::{offset_of, size_of};
use core::sync::atomic::{fence, Ordering};

/// Register offsets in BAR2. The width of each access is the register's own.
pub mod reg {
    /// Station address, 6 bytes.
    pub const IDR0: u32 = 0x00;
    /// Multicast filter, 8 bytes.
    pub const MAR0: u32 = 0x08;
    /// Transmit ring address. The high word is written first.
    pub const TNPDS_LO: u32 = 0x20;
    pub const TNPDS_HI: u32 = 0x24;
    pub const INT_CFG0: u32 = 0x34;
    /// 8 bits.
    pub const CHIP_CMD: u32 = 0x37;
    pub const INTR_MASK: u32 = 0x38;
    /// Write 1 clears.
    pub const INTR_STATUS: u32 = 0x3C;
    pub const TX_CONFIG: u32 = 0x40;
    pub const RX_CONFIG: u32 = 0x44;
    /// 8 bits.
    pub const CFG9346: u32 = 0x50;
    /// 16 bits, read-only.
    pub const PHY_STATUS: u32 = 0x6C;
    /// 16 bits.
    pub const TX_POLL: u32 = 0x90;
    pub const MAC_OCP: u32 = 0xB0;
    /// The PHY's registers, one access at a time.
    pub const GPHY_OCP: u32 = 0xB8;
    pub const RX_DESC_MODE: u32 = 0xD8;
    /// 16 bits.
    pub const RX_MAX_SIZE: u32 = 0xDA;
    /// 16 bits.
    pub const CPLUS_CMD: u32 = 0xE0;
    /// 16 bits.
    pub const INTR_MITIGATE: u32 = 0xE2;
    /// Receive ring address. The high word is written first.
    pub const RDSAR_LO: u32 = 0xE4;
    pub const RDSAR_HI: u32 = 0xE8;
    pub const MTPS: u32 = 0xEC;
    pub const MISC: u32 = 0xF0;
    /// The factory station address, 6 bytes, read-only.
    pub const IDR_BACKUP: u32 = 0x19E0;
}

/// The register block a driver needs mapped: everything up to the backup station address.
pub const MMIO_LEN: u64 = reg::IDR_BACKUP as u64 + 6;

pub const CMD_RESET: u8 = 0x10;
pub const CMD_RX_ENABLE: u8 = 0x08;
pub const CMD_TX_ENABLE: u8 = 0x04;

pub const INTR_RX_OK: u32 = 1 << 0;
pub const INTR_RX_ERR: u32 = 1 << 1;
pub const INTR_TX_OK: u32 = 1 << 2;
pub const INTR_TX_ERR: u32 = 1 << 3;
pub const INTR_RX_DESC_UNAVAIL: u32 = 1 << 4;
pub const INTR_LINK_CHG: u32 = 1 << 5;
pub const INTR_SYS_ERR: u32 = 1 << 15;
/// What `start` leaves in the interrupt mask.
pub const INTR_ENABLED: u32 = 0x803F;

/// The chip's identity: `TxConfig` bits 30:20 under `XID_MASK`.
pub const XID_SHIFT: u32 = 20;
pub const XID_MASK: u32 = 0x7CF;
pub const XID_ACCEPTED: [u16; 2] = [0x609, 0x641];
pub const XID_RTL8126: [u16; 3] = [0x649, 0x64A, 0x64B];
pub const XID_RTL8127: [u16; 4] = [0x6C8, 0x6C9, 0x6CA, 0x6CB];
pub const PCI_VENDOR_REALTEK: u16 = 0x10EC;
pub const PCI_DEV_RTL8125: u16 = 0x8125;
pub const PCI_DEV_RTL8126: u16 = 0x8126;
pub const PCI_DEV_RTL8127: u16 = 0x8127;
pub const MISC_RXDV_GATED_EN: u32 = 1 << 19;
pub const MTPS_VALUE: u8 = 0x3B;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChipKind { R8125, R8126, R8127 }

impl ChipKind {
    pub fn from_xid(xid: u16) -> Option<Self> {
        if XID_ACCEPTED.contains(&xid) { Some(Self::R8125) }
        else if XID_RTL8126.contains(&xid) { Some(Self::R8126) }
        else if XID_RTL8127.contains(&xid) { Some(Self::R8127) }
        else { None }
    }
}
/// DMA burst 10:8 = 7 (unlimited), interframe gap 25:24 = 3 (the standard 96 bit times).
pub const TX_CONFIG_VALUE: u32 = (7 << 8) | (3 << 24);

pub const RX_ACCEPT_MY_PHYS: u32 = 1 << 1;
pub const RX_ACCEPT_MULTICAST: u32 = 1 << 2;
pub const RX_ACCEPT_BROADCAST: u32 = 1 << 3;
/// Frames for this station, multicast and broadcast; DMA burst 10:8 = 7; fetch 30:27 = 8.
pub const RX_CONFIG_VALUE: u32 = RX_ACCEPT_MY_PHYS | RX_ACCEPT_MULTICAST | RX_ACCEPT_BROADCAST | (7 << 8) | (8 << 27);

pub const CFG9346_UNLOCK: u8 = 0xC0;
pub const CFG9346_LOCK: u8 = 0x00;

pub const PHY_STATUS_FULL_DUPLEX: u16 = 1 << 0;
pub const PHY_STATUS_LINK: u16 = 1 << 1;
pub const PHY_STATUS_10M: u16 = 1 << 2;
pub const PHY_STATUS_100M: u16 = 1 << 3;
pub const PHY_STATUS_1000M: u16 = 1 << 4;
pub const PHY_STATUS_2500M: u16 = 1 << 10;
pub const PHY_STATUS_5000M: u16 = 1 << 12;
pub const PHY_STATUS_10000M: u16 = 1 << 13;

pub const TX_POLL_QUEUE0: u16 = 1 << 0;

/// `GPHY_OCP` holds `reg << 15 | data`. A write sets this bit and the PHY clears it when the
/// write is done; a read leaves it clear and the PHY sets it when `data` is valid.
pub const OCP_FLAG: u32 = 1 << 31;
/// Standard PHY register `r` is OCP register `0xA400 + 2r`.
pub const OCP_BMCR: u32 = 0xA400;
pub const BMCR_RESTART_AUTONEG: u16 = 1 << 9;
pub const BMCR_POWER_DOWN: u16 = 1 << 11;
pub const BMCR_AUTONEG_ENABLE: u16 = 1 << 12;
/// The 2.5 Gb/s advertisement.
pub const OCP_ADV_2500: u32 = 0xA5D4;
pub const ADV_2500_FULL: u16 = 1 << 7;
pub const ADV_5000_FULL: u16 = 1 << 8;
pub const ADV_10000_FULL: u16 = 1 << 12;

/// The longest frame the receiver takes: 1518 bytes with the check sequence, plus a VLAN tag.
pub const RX_MAX_SIZE_VALUE: u16 = 1522;
pub const CPLUS_RX_CHECKSUM: u16 = 1 << 5;
pub const CPLUS_RX_VLAN_STRIP: u16 = 1 << 6;

/// One ring entry, as the device reads it: 16 bytes, little-endian.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Desc {
    pub opts1: u32,
    pub opts2: u32,
    pub addr: u64,
}

pub const DESC_LEN: usize = size_of::<Desc>();
const OPTS1: usize = offset_of!(Desc, opts1);
const OPTS2: usize = offset_of!(Desc, opts2);
const ADDR: usize = offset_of!(Desc, addr);
const _: () = assert!(DESC_LEN == 16 && OPTS1 == 0 && OPTS2 == 4 && ADDR == 8);

impl Desc {
    pub fn from_le_bytes(b: [u8; DESC_LEN]) -> Self {
        Self {
            opts1: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            opts2: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
            addr: u64::from_le_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]),
        }
    }

    pub fn to_le_bytes(self) -> [u8; DESC_LEN] {
        let mut b = [0u8; DESC_LEN];
        b[0..4].copy_from_slice(&self.opts1.to_le_bytes());
        b[4..8].copy_from_slice(&self.opts2.to_le_bytes());
        b[8..16].copy_from_slice(&self.addr.to_le_bytes());
        b
    }
}

/// The device owns the descriptor and its buffer.
pub const DESC_OWN: u32 = 1 << 31;
/// The last descriptor of its ring: the next one is the first.
pub const RING_END: u32 = 1 << 30;
pub const FIRST_FRAG: u32 = 1 << 29;
pub const LAST_FRAG: u32 = 1 << 28;
/// Receive error summary.
pub const RX_RES: u32 = 1 << 21;
/// A received frame's length in `opts1`, its 4 check-sequence bytes included.
pub const RX_LEN_MASK: u32 = 0x3FFF;
/// The frame check sequence the device leaves behind every received frame.
pub const CRC_LEN: usize = 4;

pub const RING_LEN: usize = 256;
pub const BUF_LEN: usize = 2048;
const RING_BYTES: usize = RING_LEN * DESC_LEN;
const BUFS_BYTES: usize = RING_LEN * BUF_LEN;
const _: () = assert!(BUF_LEN as u32 <= RX_LEN_MASK && ETH_MAX_FRAME + CRC_LEN <= BUF_LEN);
// The ring positions are free-running 16-bit counters: they wrap where the ring does.
const _: () = assert!(65536 % RING_LEN == 0);

const RESET_NS: u64 = 100_000_000;
const RESET_POLL_NS: u64 = 100_000;
const PHY_NS: u64 = 1_000_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Link {
    pub up: bool,
    pub mbps: u16,
    pub full_duplex: bool,
}

/// The chip's identity, for a caller that reports a chip `start` refused.
pub fn xid(mmio: &impl Mmio) -> u16 {
    ((mmio.r32(reg::TX_CONFIG) >> XID_SHIFT) & XID_MASK) as u16
}

/// Checks `done` until it holds or `timeout_ns` passed, waiting `step_ns` between looks
/// (0: spinning).
fn poll(clock: &impl Clock, timeout_ns: u64, step_ns: u64, mut done: impl FnMut() -> bool) -> bool {
    let deadline = clock.now_ns().saturating_add(timeout_ns);
    loop {
        if done() {
            return true;
        }
        if clock.now_ns() >= deadline {
            return false;
        }
        if step_ns == 0 {
            core::hint::spin_loop();
        } else {
            clock.wait(step_ns);
        }
    }
}

/// Silences the chip: no interrupt, no transfer, and after the soft reset (bounded at 100 ms)
/// no ring address either, so it touches no memory until it is started again. A kernel calls
/// this before it lets a chip it has not started yet master the bus, and to stop one it runs
/// (a kexec): it needs the registers alone, no `Nic` and no lock around one.
///
/// A chip that does not finish its reset (`Io`) still has both directions off and its mask
/// empty; the caller takes bus mastering away next.
pub fn halt(mmio: &impl Mmio, clock: &impl Clock) -> Result<(), HalError> {
    mmio.w8(reg::INT_CFG0, 0);
    mmio.w32(reg::INTR_MASK, 0);
    mmio.w32(reg::MISC, mmio.r32(reg::MISC) | MISC_RXDV_GATED_EN);
    mmio.w8(reg::CHIP_CMD, 0);
    mmio.w32(reg::INTR_STATUS, u32::MAX);
    mmio.w8(reg::CHIP_CMD, CMD_RESET);
    if !poll(clock, RESET_NS, RESET_POLL_NS, || mmio.r8(reg::CHIP_CMD) & CMD_RESET == 0) {
        return Err(HalError::Io);
    }
    mmio.w32(reg::INTR_STATUS, u32::MAX);
    Ok(())
}

/// Program and read back the descriptor format before giving the chip any DMA address.
fn legacy_descriptors(mmio: &impl Mmio, kind: ChipKind) -> bool {
    let cplus = mmio.r16(reg::CPLUS_CMD) & !(CPLUS_RX_CHECKSUM | CPLUS_RX_VLAN_STRIP);
    mmio.w16(reg::CPLUS_CMD, cplus);
    if kind != ChipKind::R8125 {
        const TX_FORMAT: u32 = 0xeb58 << 15;
        mmio.w32(reg::MAC_OCP, TX_FORMAT);
        let legacy = mmio.r32(reg::MAC_OCP) as u16 & !3;
        mmio.w32(reg::MAC_OCP, OCP_FLAG | TX_FORMAT | u32::from(legacy));
        mmio.w32(reg::MAC_OCP, TX_FORMAT);
        let tx_format = mmio.r32(reg::MAC_OCP);
        mmio.w8(reg::RX_DESC_MODE, mmio.r8(reg::RX_DESC_MODE) & !2);
        if tx_format & 3 != 0 || mmio.r8(reg::RX_DESC_MODE) & 2 != 0 { return false; }
    }
    mmio.r16(reg::CPLUS_CMD) & (CPLUS_RX_CHECKSUM | CPLUS_RX_VLAN_STRIP) == 0
}

/// Startup readback. A PHY can be awake and negotiating for seconds before link-up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhySetup {
    pub bmcr: Option<u16>,
    pub advertisement: Option<u16>,
    pub timeouts: u8,
}

impl PhySetup {
    fn read(&mut self, mmio: &impl Mmio, clock: &impl Clock, ocp: u32) -> Option<u16> {
        mmio.w32(reg::GPHY_OCP, ocp << 15);
        if poll(clock, PHY_NS, 0, || mmio.r32(reg::GPHY_OCP) & OCP_FLAG != 0) {
            Some(mmio.r32(reg::GPHY_OCP) as u16)
        } else {
            self.timeouts += 1;
            None
        }
    }

    fn write(&mut self, mmio: &impl Mmio, clock: &impl Clock, ocp: u32, value: u16) -> bool {
        mmio.w32(reg::GPHY_OCP, OCP_FLAG | ocp << 15 | u32::from(value));
        let done = poll(clock, PHY_NS, 0, || mmio.r32(reg::GPHY_OCP) & OCP_FLAG == 0);
        self.timeouts += u8::from(!done);
        done
    }
}

fn read_link(mmio: &impl Mmio) -> Link {
    let status = mmio.r16(reg::PHY_STATUS);
    let speeds = [(PHY_STATUS_10000M, 10000), (PHY_STATUS_5000M, 5000), (PHY_STATUS_2500M, 2500),
        (PHY_STATUS_1000M, 1000), (PHY_STATUS_100M, 100), (PHY_STATUS_10M, 10)];
    let mbps = speeds.iter().find(|(bit, _)| status & bit != 0).map_or(0, |&(_, mbps)| mbps);
    let up = status & PHY_STATUS_LINK != 0;
    Link { up, mbps: if up { mbps } else { 0 }, full_duplex: up && status & PHY_STATUS_FULL_DUPLEX != 0 }
}

/// A power-up write may time out even when it took effect. Recheck before
/// touching a negotiation that may already be in progress.
fn phy_bring_up(mmio: &impl Mmio, clock: &impl Clock, kind: ChipKind) -> PhySetup {
    let mut phy = PhySetup::default();
    if let Some(bmcr) = phy.read(mmio, clock, OCP_BMCR).filter(|bmcr| bmcr & BMCR_POWER_DOWN != 0) {
        phy.write(mmio, clock, OCP_BMCR, bmcr & !BMCR_POWER_DOWN);
    }
    let mut offer_changed = false;
    let speeds = match kind {
        ChipKind::R8125 => ADV_2500_FULL,
        ChipKind::R8126 => ADV_2500_FULL | ADV_5000_FULL,
        ChipKind::R8127 => ADV_2500_FULL | ADV_5000_FULL | ADV_10000_FULL,
    };
    phy.advertisement = phy.read(mmio, clock, OCP_ADV_2500);
    if let Some(adv) = phy.advertisement {
        let offer = (adv & !(ADV_2500_FULL | ADV_5000_FULL | ADV_10000_FULL)) | speeds;
        if adv != offer {
            let written = phy.write(mmio, clock, OCP_ADV_2500, offer);
            phy.advertisement = phy.read(mmio, clock, OCP_ADV_2500);
            offer_changed = phy.advertisement.map_or(written, |current| current == offer);
        }
    }
    phy.bmcr = phy.read(mmio, clock, OCP_BMCR);
    if let Some(bmcr) = phy.bmcr {
        let restart = offer_changed || bmcr & BMCR_AUTONEG_ENABLE == 0;
        if restart || bmcr & BMCR_POWER_DOWN != 0 {
            let wake = (bmcr & !BMCR_POWER_DOWN) | BMCR_AUTONEG_ENABLE;
            phy.write(mmio, clock, OCP_BMCR, if restart { wake | BMCR_RESTART_AUTONEG } else { wake });
            phy.bmcr = phy.read(mmio, clock, OCP_BMCR);
        }
    }
    phy
}

fn mac_is_valid(mac: [u8; 6]) -> bool {
    mac != [0; 6] && mac[0] & 1 == 0
}

fn read_mac(mmio: &impl Mmio, at: u32) -> [u8; 6] {
    core::array::from_fn(|i| mmio.r8(at + i as u32))
}

/// The station address: the one the chip holds, else the factory one (which then becomes the
/// one the chip filters on). The configuration registers must be unlocked.
fn station_address(mmio: &impl Mmio, mac_override: Option<[u8; 6]>) -> Option<[u8; 6]> {
    let current = read_mac(mmio, reg::IDR0);
    let mac = mac_override.filter(|&mac| mac_is_valid(mac)).or_else(|| {
        if mac_is_valid(current) { Some(current) }
        else { Some(read_mac(mmio, reg::IDR_BACKUP)).filter(|&mac| mac_is_valid(mac)) }
    })?;
    if mac != current {
        mmio.w32(reg::IDR0, u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]));
        mmio.w16(reg::IDR0 + 4, u16::from_le_bytes([mac[4], mac[5]]));
    }
    Some(mac)
}

const fn ring_end(slot: usize) -> u32 {
    if slot == RING_LEN - 1 {
        RING_END
    } else {
        0
    }
}

/// The two rings, then the transmit and the receive buffers. On a failure every buffer
/// already taken goes back.
fn alloc_memory<A: DmaAlloc>(dma: &mut A) -> Result<[A::Buf; 4], HalError> {
    let mut taken: [Option<A::Buf>; 4] = [None, None, None, None];
    for (i, bytes) in [RING_BYTES, RING_BYTES, BUFS_BYTES, BUFS_BYTES].into_iter().enumerate() {
        match dma.alloc(bytes, false) {
            Ok(buf) if buf.len() >= bytes && (i >= 2 || buf.bus() % 256 == 0)
                && buf.bus().checked_add((bytes - 1) as u64).is_some() => taken[i] = Some(buf),
            other => {
                let error = match other {
                    Ok(buf) => {
                        let error = if buf.len() < bytes { HalError::OutOfMemory }
                            else if i < 2 && buf.bus() % 256 != 0 { HalError::UnalignedAddress }
                            else { HalError::InvalidArg };
                        dma.free(buf);
                        error
                    }
                    Err(e) => e,
                };
                taken.into_iter().flatten().for_each(|buf| dma.free(buf));
                return Err(error);
            }
        }
    }
    match taken {
        [Some(tx_ring), Some(rx_ring), Some(tx_bufs), Some(rx_bufs)] => Ok([tx_ring, rx_ring, tx_bufs, rx_bufs]),
        _ => Err(HalError::OutOfMemory),
    }
}

pub struct Nic<M: Mmio, B: DmaMem> {
    kind: ChipKind,
    phy_setup: PhySetup,
    start_cmd: u8,
    mmio: M,
    tx_ring: B,
    rx_ring: B,
    tx_bufs: B,
    rx_bufs: B,
    /// The next transmit descriptor to fill, and the oldest the device may still hold.
    tx_cur: u16,
    tx_dirty: u16,
    /// Software owns the single-vector mask while running with a timed RX service loop.
    moderated_mask: Option<u32>,
    /// The next receive descriptor the device fills.
    rx_cur: u16,
    mac: [u8; 6],
    /// Received frames that were not one whole good frame; their descriptors were recycled.
    rx_bad: u64,
    /// Every interrupt status bit acknowledged since `take_events`.
    events: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacState {
    pub start_cmd: u8,
    pub rings_match: bool,
    pub gated: bool,
    pub tx_config: u32,
    pub rx_config: u32,
}

fn enable_mac(mmio: &impl Mmio) -> u8 {
    mmio.w32(reg::MISC, mmio.r32(reg::MISC) & !MISC_RXDV_GATED_EN);
    mmio.w8(reg::CHIP_CMD, CMD_RX_ENABLE | CMD_TX_ENABLE);
    // Older chips latch the configuration words only while running.
    mmio.w32(reg::TX_CONFIG, TX_CONFIG_VALUE);
    mmio.w32(reg::RX_CONFIG, RX_CONFIG_VALUE);
    mmio.r8(reg::CHIP_CMD)
}

impl<M: Mmio, B: DmaMem> Nic<M, B> {
    /// Resets and starts the chip behind `mmio`. `Unsupported` for a chip this driver does not
    /// know (`xid` names it), `Corrupt` when it holds no usable station address, `Io` when it
    /// does not come out of its reset. Whatever fails, the chip is left silent and no memory is
    /// kept.
    pub fn start<A: DmaAlloc<Buf = B>>(mmio: M, dma: &mut A, clock: &impl Clock) -> Result<Self, HalError> {
        Self::start_with_mac(mmio, dma, clock, None)
    }

    pub fn chip_kind(&self) -> ChipKind { self.kind }

    pub fn phy_setup(&self) -> PhySetup { self.phy_setup }

    /// Software queue cursors and the current hardware command/status bytes.
    /// This does not acknowledge interrupts or change descriptor ownership.
    pub fn queue_status(&self) -> (u16, u16, u8, u32) {
        (self.tx_cur, self.rx_cur, self.mmio.r8(reg::CHIP_CMD), self.mmio.r32(reg::INTR_STATUS))
    }

    fn rings_match(&self) -> bool {
        let address = |lo, hi| u64::from(self.mmio.r32(lo)) | (u64::from(self.mmio.r32(hi)) << 32);
        address(reg::TNPDS_LO, reg::TNPDS_HI) == self.tx_ring.bus()
            && address(reg::RDSAR_LO, reg::RDSAR_HI) == self.rx_ring.bus()
    }

    pub fn mac_state(&self) -> MacState {
        MacState {
            start_cmd: self.start_cmd,
            rings_match: self.rings_match(),
            gated: self.mmio.r32(reg::MISC) & MISC_RXDV_GATED_EN != 0,
            tx_config: self.mmio.r32(reg::TX_CONFIG),
            rx_config: self.mmio.r32(reg::RX_CONFIG),
        }
    }

    pub fn start_with_mac<A: DmaAlloc<Buf = B>>(mmio: M, dma: &mut A, clock: &impl Clock, mac_override: Option<[u8; 6]>) -> Result<Self, HalError> {
        let kind = ChipKind::from_xid(xid(&mmio)).ok_or(HalError::Unsupported)?;
        halt(&mmio, clock)?;
        mmio.w8(reg::INT_CFG0, 0);
        mmio.w8(reg::CFG9346, CFG9346_UNLOCK);
        let Some(mac) = station_address(&mmio, mac_override) else {
            mmio.w8(reg::CFG9346, CFG9346_LOCK);
            return Err(HalError::Corrupt);
        };
        if !legacy_descriptors(&mmio, kind) {
            mmio.w8(reg::CFG9346, CFG9346_LOCK);
            return Err(HalError::Io);
        }
        let [tx_ring, rx_ring, tx_bufs, rx_bufs] = match alloc_memory(dma) {
            Ok(memory) => memory,
            Err(e) => {
                mmio.w8(reg::CFG9346, CFG9346_LOCK);
                return Err(e);
            }
        };
        for slot in 0..RING_LEN {
            let (d, buf) = (slot * DESC_LEN, (slot * BUF_LEN) as u64);
            tx_ring.w64(d + ADDR, tx_bufs.bus() + buf);
            tx_ring.w32(d + OPTS2, 0);
            tx_ring.w32(d + OPTS1, ring_end(slot));
            rx_ring.w64(d + ADDR, rx_bufs.bus() + buf);
            rx_ring.w32(d + OPTS2, 0);
            rx_ring.w32(d + OPTS1, DESC_OWN | ring_end(slot) | BUF_LEN as u32);
        }
        fence(Ordering::Release);
        mmio.w32(reg::TNPDS_HI, (tx_ring.bus() >> 32) as u32);
        mmio.w32(reg::TNPDS_LO, tx_ring.bus() as u32);
        mmio.w32(reg::RDSAR_HI, (rx_ring.bus() >> 32) as u32);
        mmio.w32(reg::RDSAR_LO, rx_ring.bus() as u32);
        mmio.w16(reg::RX_MAX_SIZE, RX_MAX_SIZE_VALUE);
        mmio.w32(reg::TX_CONFIG, TX_CONFIG_VALUE);
        mmio.w32(reg::RX_CONFIG, RX_CONFIG_VALUE);
        mmio.w32(reg::MAR0, u32::MAX);
        mmio.w32(reg::MAR0 + 4, u32::MAX);
        mmio.w8(reg::MTPS, MTPS_VALUE);
        let phy_setup = phy_bring_up(&mmio, clock, kind);
        let start_cmd = enable_mac(&mmio);
        mmio.w8(reg::CFG9346, CFG9346_LOCK);
        mmio.w32(reg::INTR_MASK, INTR_ENABLED);
        Ok(Self { kind, phy_setup, start_cmd, mmio, tx_ring, rx_ring, tx_bufs, rx_bufs, tx_cur: 0, tx_dirty: 0, moderated_mask: None, rx_cur: 0, mac, rx_bad: 0, events: 0 })
    }

    /// The service thread reclaims completed descriptors as it sends. Leave TX
    /// errors enabled and request a completion interrupt only under pressure.
    pub fn enable_moderation(&mut self) {
        let mask = INTR_ENABLED & !INTR_TX_OK;
        self.moderated_mask = Some(mask);
        self.mmio.w32(reg::INTR_MASK, mask);
    }

    /// Coalesce arrivals during the service thread's timed drain. On resume,
    /// flush the posted mask write before the caller rechecks the DMA ring.
    /// Use the mask documented in net.rtl8125b. The legacy INTR_MITIGATE
    /// timer encoding is unverified on this generation.
    pub fn moderate_rx(&mut self, pause: bool) {
        let Some(mask) = &mut self.moderated_mask else { return };
        let next = if pause { *mask & !INTR_RX_OK } else { *mask | INTR_RX_OK };
        if next != *mask {
            *mask = next;
            self.mmio.w32(reg::INTR_MASK, next);
            if !pause {
                let _ = self.mmio.r32(reg::INTR_MASK);
            }
        }
    }

    /// Takes back the transmit descriptors the device is done with.
    fn reclaim(&mut self) {
        let start = self.tx_dirty;
        while self.tx_dirty != self.tx_cur {
            let slot = self.tx_dirty as usize % RING_LEN;
            if self.tx_ring.r32(slot * DESC_LEN + OPTS1) & DESC_OWN != 0 {
                break;
            }
            self.tx_dirty = self.tx_dirty.wrapping_add(1);
        }
        if self.tx_dirty != start {
            fence(Ordering::Acquire);
        }
        // Arm before the last eighth of the ring, disarm after a quarter
        // is free. Preserve the RX mask throughout a timed receive drain.
        if let Some(mask) = &mut self.moderated_mask {
            let used = self.tx_cur.wrapping_sub(self.tx_dirty) as usize;
            if used >= RING_LEN * 7 / 8 && *mask & INTR_TX_OK == 0 {
                *mask |= INTR_TX_OK;
                self.mmio.w32(reg::INTR_MASK, *mask);
            } else if used <= RING_LEN * 3 / 4 && *mask & INTR_TX_OK != 0 {
                *mask &= !INTR_TX_OK;
                self.mmio.w32(reg::INTR_MASK, *mask);
            }
        }
    }

    /// Sends one Ethernet frame, padded to the 60-byte minimum. `false` when the frame is empty
    /// or longer than 1514 bytes, or the device still holds every transmit descriptor: the
    /// sender repeats.
    pub fn send(&mut self, frame: &[u8]) -> bool {
        self.reclaim();
        if frame.is_empty() || frame.len() > ETH_MAX_FRAME || self.tx_cur.wrapping_sub(self.tx_dirty) as usize >= RING_LEN {
            return false;
        }
        let slot = self.tx_cur as usize % RING_LEN;
        let at = slot * BUF_LEN;
        self.tx_bufs.write(at, frame);
        if frame.len() < ETH_MIN_FRAME {
            self.tx_bufs.write(at + frame.len(), &[0u8; ETH_MIN_FRAME][frame.len()..]);
        }
        let d = slot * DESC_LEN;
        self.tx_ring.w32(d + OPTS2, 0);
        // The word that hands the descriptor over goes last: the device sees it whole.
        fence(Ordering::Release);
        self.tx_ring.w32(d + OPTS1, DESC_OWN | ring_end(slot) | FIRST_FRAG | LAST_FRAG | frame.len().max(ETH_MIN_FRAME) as u32);
        self.tx_cur = self.tx_cur.wrapping_add(1);
        fence(Ordering::Release);
        self.mmio.w16(reg::TX_POLL, TX_POLL_QUEUE0);
        true
    }

    /// Acknowledges everything the status register holds. After the write the register is
    /// empty, so whatever the device reports next raises its interrupt again.
    fn ack_status(&mut self) {
        let status = self.mmio.r32(reg::INTR_STATUS);
        if status != 0 {
            self.mmio.w32(reg::INTR_STATUS, status);
            self.events |= status;
            // A PHY can finish training with both engines stopped. Keep
            // the existing descriptors, including any packet queued early.
            if status & INTR_LINK_CHG != 0 && self.link().up
                && self.mmio.r8(reg::CHIP_CMD) & (CMD_RESET | CMD_TX_ENABLE | CMD_RX_ENABLE) == 0
                && self.rings_match()
            {
                self.mmio.w8(reg::CFG9346, CFG9346_UNLOCK);
                let cmd = enable_mac(&self.mmio);
                self.mmio.w8(reg::CFG9346, CFG9346_LOCK);
                if cmd & CMD_TX_ENABLE != 0 && !self.tx_idle() {
                    self.mmio.w16(reg::TX_POLL, TX_POLL_QUEUE0);
                }
            }
        }
    }

    /// The next received frame, copied into `out` (longer frames are cut), without its check
    /// sequence. Never waits. `None` when there is none: the status was then acknowledged and
    /// the ring looked at once more after that, so a frame that arrives from here on raises
    /// the interrupt. A frame that is not one whole good frame is counted and skipped.
    pub fn recv(&mut self, out: &mut [u8]) -> Option<usize> {
        let mut acknowledged = false;
        // A device that reports nothing but bad frames ends the call after one turn of the ring.
        for _ in 0..=RING_LEN {
            let slot = self.rx_cur as usize % RING_LEN;
            let d = slot * DESC_LEN;
            let opts1 = self.rx_ring.r32(d + OPTS1);
            if opts1 & DESC_OWN != 0 {
                if acknowledged {
                    return None;
                }
                self.ack_status();
                acknowledged = true;
                continue;
            }
            fence(Ordering::Acquire);
            let len = ((opts1 & RX_LEN_MASK) as usize).saturating_sub(CRC_LEN);
            let good = opts1 & (FIRST_FRAG | LAST_FRAG | RX_RES) == FIRST_FRAG | LAST_FRAG && len != 0 && len + CRC_LEN <= BUF_LEN;
            let copied = len.min(out.len());
            if good {
                self.rx_bufs.read(slot * BUF_LEN, &mut out[..copied]);
            } else {
                self.rx_bad += 1;
            }
            // The buffer goes straight back to the device.
            self.rx_ring.w32(d + OPTS2, 0);
            fence(Ordering::Release);
            self.rx_ring.w32(d + OPTS1, DESC_OWN | ring_end(slot) | BUF_LEN as u32);
            self.rx_cur = self.rx_cur.wrapping_add(1);
            if good {
                return Some(copied);
            }
        }
        None
    }

    /// True once the device has sent every frame it was given.
    pub fn tx_idle(&mut self) -> bool {
        self.reclaim();
        self.tx_dirty == self.tx_cur
    }

    pub fn link(&self) -> Link {
        read_link(&self.mmio)
    }

    pub fn mac(&self) -> [u8; 6] {
        self.mac
    }

    /// Received frames that were skipped: fragments, and frames the device marked bad.
    pub fn rx_bad(&self) -> u64 {
        self.rx_bad
    }

    /// The interrupt status bits `recv` acknowledged since the last call (`INTR_*`).
    pub fn take_events(&mut self) -> u32 {
        core::mem::take(&mut self.events)
    }

    /// Stops the chip (kexec): after this it sends nothing, raises nothing and touches none of
    /// its memory. The driver sends and receives nothing afterwards either. After an error the
    /// chip did not confirm that: its memory must not be used again.
    pub fn stop(&mut self, clock: &impl Clock) -> Result<(), HalError> {
        let halted = halt(&self.mmio, clock);
        self.tx_dirty = self.tx_cur;
        self.moderated_mask = None;
        halted
    }
}

impl<M: Mmio, B: DmaMem> NetDevice for Nic<M, B> {
    fn mac(&self) -> [u8; 6] { self.mac() }
    fn link(&self) -> NetLink {
        let Link { up, mbps, full_duplex } = self.link();
        NetLink { up, speed_mbps: mbps, full_duplex }
    }
    fn send(&mut self, frame: &[u8]) -> bool { self.send(frame) }
    fn recv(&mut self, out: &mut [u8]) -> Option<usize> { self.recv(out) }
    fn tx_idle(&mut self) -> bool { self.tx_idle() }
    fn rx_bad(&self) -> u64 { self.rx_bad() }
}

#[cfg(test)]
mod tests;
