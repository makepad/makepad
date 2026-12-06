//! The 2.5 GbE NIC (`10ec:8125`) logic over `drv::{Mmio, DmaAlloc, Clock}`: lane 5C.
//!
//! Raw Ethernet frames in and out, nothing more. The registers are the 64 KiB block behind
//! BAR2; the device's one interrupt message is routed by the kernel, whose handler only counts
//! and wakes, so the status register is acknowledged here, in `recv`.
//!
//! All memory is the driver's own, taken once in `start`: a transmit and a receive ring of
//! `RING_LEN` descriptors and one `BUF_LEN` buffer per descriptor. A descriptor's buffer
//! address never changes; only its first word passes between the driver and the device.
//!
//! Cost per frame: one copy (at most 1514 bytes) and, for a send, one register write. `send`
//! and `recv` never allocate or wait. A `recv` that finds the ring empty costs one register
//! read, and one write when the status held anything.
//!
//! The PHY runs on its power-on tables: no vendor patch is loaded, and nothing here ever
//! writes the EEPROM or the efuse.
#![deny(unsafe_code)]

use crate::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use crate::hal::HalError;
use crate::net_proto::{ETH_MAX_FRAME, ETH_MIN_FRAME};
use core::mem::{offset_of, size_of};

/// Register offsets in BAR2. The width of each access is the register's own.
pub mod reg {
    /// Station address, 6 bytes.
    pub const IDR0: u32 = 0x00;
    /// Multicast filter, 8 bytes.
    pub const MAR0: u32 = 0x08;
    /// Transmit ring address. The high word is written first.
    pub const TNPDS_LO: u32 = 0x20;
    pub const TNPDS_HI: u32 = 0x24;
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
    /// The PHY's registers, one access at a time.
    pub const GPHY_OCP: u32 = 0xB8;
    /// 16 bits.
    pub const RX_MAX_SIZE: u32 = 0xDA;
    /// 16 bits.
    pub const CPLUS_CMD: u32 = 0xE0;
    /// 16 bits.
    pub const INTR_MITIGATE: u32 = 0xE2;
    /// Receive ring address. The high word is written first.
    pub const RDSAR_LO: u32 = 0xE4;
    pub const RDSAR_HI: u32 = 0xE8;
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
    mmio.w32(reg::INTR_MASK, 0);
    mmio.w8(reg::CHIP_CMD, 0);
    mmio.w32(reg::INTR_STATUS, u32::MAX);
    mmio.w8(reg::CHIP_CMD, CMD_RESET);
    if !poll(clock, RESET_NS, RESET_POLL_NS, || mmio.r8(reg::CHIP_CMD) & CMD_RESET == 0) {
        return Err(HalError::Io);
    }
    mmio.w32(reg::INTR_STATUS, u32::MAX);
    Ok(())
}

fn phy_read(mmio: &impl Mmio, clock: &impl Clock, ocp: u32) -> Option<u16> {
    mmio.w32(reg::GPHY_OCP, ocp << 15);
    poll(clock, PHY_NS, 0, || mmio.r32(reg::GPHY_OCP) & OCP_FLAG != 0).then(|| mmio.r32(reg::GPHY_OCP) as u16)
}

fn phy_write(mmio: &impl Mmio, clock: &impl Clock, ocp: u32, value: u16) -> bool {
    mmio.w32(reg::GPHY_OCP, OCP_FLAG | ocp << 15 | u32::from(value));
    poll(clock, PHY_NS, 0, || mmio.r32(reg::GPHY_OCP) & OCP_FLAG == 0)
}

fn read_link(mmio: &impl Mmio) -> Link {
    let status = mmio.r16(reg::PHY_STATUS);
    let mbps = [(PHY_STATUS_2500M, 2500), (PHY_STATUS_1000M, 1000), (PHY_STATUS_100M, 100), (PHY_STATUS_10M, 10)].iter().find(|(bit, _)| status & bit != 0).map_or(0, |&(_, mbps)| mbps);
    let up = status & PHY_STATUS_LINK != 0;
    Link { up, mbps: if up { mbps } else { 0 }, full_duplex: up && status & PHY_STATUS_FULL_DUPLEX != 0 }
}

/// Wakes the PHY and lets it offer 2.5 Gb/s. It never waits for the link: a negotiation takes
/// seconds on a cable, and its end is an event (`INTR_LINK_CHG`, which `recv` acknowledges and
/// `take_events` hands on). A negotiation is started here only where none would run with what
/// the PHY now offers: it is switched off in BMCR, or the 2.5 Gb/s offer was just added. One
/// that is under way is left alone. A PHY that does not answer is left as it is: the link it
/// has is the link there is.
///
/// Cost: at most three PHY reads and three writes, each bounded at 1 ms.
fn phy_bring_up(mmio: &impl Mmio, clock: &impl Clock) {
    if let Some(bmcr) = phy_read(mmio, clock, OCP_BMCR).filter(|bmcr| bmcr & BMCR_POWER_DOWN != 0) {
        phy_write(mmio, clock, OCP_BMCR, bmcr & !BMCR_POWER_DOWN);
    }
    let mut offer_changed = false;
    if let Some(adv) = phy_read(mmio, clock, OCP_ADV_2500).filter(|adv| adv & ADV_2500_FULL == 0) {
        offer_changed = phy_write(mmio, clock, OCP_ADV_2500, adv | ADV_2500_FULL);
    }
    if let Some(bmcr) = phy_read(mmio, clock, OCP_BMCR).filter(|bmcr| offer_changed || bmcr & BMCR_AUTONEG_ENABLE == 0) {
        phy_write(mmio, clock, OCP_BMCR, (bmcr & !BMCR_POWER_DOWN) | BMCR_AUTONEG_ENABLE | BMCR_RESTART_AUTONEG);
    }
}

fn mac_is_valid(mac: [u8; 6]) -> bool {
    mac != [0; 6] && mac[0] & 1 == 0
}

fn read_mac(mmio: &impl Mmio, at: u32) -> [u8; 6] {
    core::array::from_fn(|i| mmio.r8(at + i as u32))
}

/// The station address: the one the chip holds, else the factory one (which then becomes the
/// one the chip filters on). The configuration registers must be unlocked.
fn station_address(mmio: &impl Mmio) -> Option<[u8; 6]> {
    let mac = read_mac(mmio, reg::IDR0);
    if mac_is_valid(mac) {
        return Some(mac);
    }
    let backup = read_mac(mmio, reg::IDR_BACKUP);
    if !mac_is_valid(backup) {
        return None;
    }
    mmio.w32(reg::IDR0, u32::from_le_bytes([backup[0], backup[1], backup[2], backup[3]]));
    mmio.w16(reg::IDR0 + 4, u16::from_le_bytes([backup[4], backup[5]]));
    Some(backup)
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
            Ok(buf) if buf.len() >= bytes => taken[i] = Some(buf),
            other => {
                let error = match other {
                    Ok(short) => {
                        dma.free(short);
                        HalError::OutOfMemory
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
    mmio: M,
    tx_ring: B,
    rx_ring: B,
    tx_bufs: B,
    rx_bufs: B,
    /// The next transmit descriptor to fill, and the oldest the device may still hold.
    tx_cur: u16,
    tx_dirty: u16,
    /// The next receive descriptor the device fills.
    rx_cur: u16,
    mac: [u8; 6],
    /// Received frames that were not one whole good frame; their descriptors were recycled.
    rx_bad: u64,
    /// Every interrupt status bit acknowledged since `take_events`.
    events: u32,
}

impl<M: Mmio, B: DmaMem> Nic<M, B> {
    /// Resets and starts the chip behind `mmio`. `Unsupported` for a chip this driver does not
    /// know (`xid` names it), `Corrupt` when it holds no usable station address, `Io` when it
    /// does not come out of its reset. Whatever fails, the chip is left silent and no memory is
    /// kept.
    pub fn start<A: DmaAlloc<Buf = B>>(mmio: M, dma: &mut A, clock: &impl Clock) -> Result<Self, HalError> {
        if !XID_ACCEPTED.contains(&xid(&mmio)) {
            return Err(HalError::Unsupported);
        }
        halt(&mmio, clock)?;
        mmio.w8(reg::CFG9346, CFG9346_UNLOCK);
        let Some(mac) = station_address(&mmio) else {
            mmio.w8(reg::CFG9346, CFG9346_LOCK);
            return Err(HalError::Corrupt);
        };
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
        mmio.w32(reg::TNPDS_HI, (tx_ring.bus() >> 32) as u32);
        mmio.w32(reg::TNPDS_LO, tx_ring.bus() as u32);
        mmio.w32(reg::RDSAR_HI, (rx_ring.bus() >> 32) as u32);
        mmio.w32(reg::RDSAR_LO, rx_ring.bus() as u32);
        mmio.w16(reg::RX_MAX_SIZE, RX_MAX_SIZE_VALUE);
        // Frames arrive as they were on the wire: no checksum verdicts, no VLAN tag taken out.
        mmio.w16(reg::CPLUS_CMD, mmio.r16(reg::CPLUS_CMD) & !(CPLUS_RX_CHECKSUM | CPLUS_RX_VLAN_STRIP));
        mmio.w32(reg::TX_CONFIG, TX_CONFIG_VALUE);
        mmio.w32(reg::RX_CONFIG, RX_CONFIG_VALUE);
        mmio.w32(reg::MAR0, u32::MAX);
        mmio.w32(reg::MAR0 + 4, u32::MAX);
        mmio.w16(reg::INTR_MITIGATE, 0);
        mmio.w8(reg::CFG9346, CFG9346_LOCK);
        mmio.w8(reg::CHIP_CMD, CMD_RX_ENABLE | CMD_TX_ENABLE);
        // Older members of this chip family take the two configuration words only once the
        // transmitter and receiver are on: written again, they hold on either kind.
        mmio.w32(reg::TX_CONFIG, TX_CONFIG_VALUE);
        mmio.w32(reg::RX_CONFIG, RX_CONFIG_VALUE);
        phy_bring_up(&mmio, clock);
        mmio.w32(reg::INTR_MASK, INTR_ENABLED);
        Ok(Self { mmio, tx_ring, rx_ring, tx_bufs, rx_bufs, tx_cur: 0, tx_dirty: 0, rx_cur: 0, mac, rx_bad: 0, events: 0 })
    }

    /// Takes back the transmit descriptors the device is done with.
    fn reclaim(&mut self) {
        while self.tx_dirty != self.tx_cur {
            let slot = self.tx_dirty as usize % RING_LEN;
            if self.tx_ring.r32(slot * DESC_LEN + OPTS1) & DESC_OWN != 0 {
                break;
            }
            self.tx_dirty = self.tx_dirty.wrapping_add(1);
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
        self.tx_ring.w32(d + OPTS1, DESC_OWN | ring_end(slot) | FIRST_FRAG | LAST_FRAG | frame.len().max(ETH_MIN_FRAME) as u32);
        self.tx_cur = self.tx_cur.wrapping_add(1);
        self.mmio.w16(reg::TX_POLL, TX_POLL_QUEUE0);
        true
    }

    /// Acknowledges everything the status register holds. After the write the register is
    /// empty, so whatever the device reports next raises its interrupt again.
    fn ack_status(&mut self) {
        let status = self.mmio.r32(reg::INTR_STATUS);
        if status != 0 {
            self.mmio.w32(reg::INTR_STATUS, u32::MAX);
            self.events |= status;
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
    /// its memory. The driver sends and receives nothing afterwards either.
    pub fn stop(&mut self, clock: &impl Clock) {
        let _ = halt(&self.mmio, clock);
        self.tx_dirty = self.tx_cur;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::vec;
    use std::vec::Vec;

    const MAC: [u8; 6] = crate::abi::NET_GUEST_MAC;

    /// The registers as plain bytes, with the three behaviours `start` waits on: the reset bit
    /// clears itself, the identity bits are read-only, and the PHY answers every access.
    struct Chip {
        bytes: RefCell<Vec<u8>>,
        tx_polls: Cell<u32>,
    }

    impl Chip {
        fn new(xid: u16, mac: [u8; 6], backup: [u8; 6]) -> Self {
            let mut bytes = vec![0u8; 0x2000];
            bytes[reg::TX_CONFIG as usize..][..4].copy_from_slice(&(u32::from(xid) << XID_SHIFT).to_le_bytes());
            bytes[reg::IDR0 as usize..][..6].copy_from_slice(&mac);
            bytes[reg::IDR_BACKUP as usize..][..6].copy_from_slice(&backup);
            bytes[reg::PHY_STATUS as usize..][..2].copy_from_slice(&(PHY_STATUS_LINK | PHY_STATUS_FULL_DUPLEX | PHY_STATUS_2500M).to_le_bytes());
            Self { bytes: RefCell::new(bytes), tx_polls: Cell::new(0) }
        }
        fn get(&self, off: u32, len: usize) -> u64 {
            let mut le = [0u8; 8];
            le[..len].copy_from_slice(&self.bytes.borrow()[off as usize..][..len]);
            u64::from_le_bytes(le)
        }
        fn put(&self, off: u32, len: usize, v: u64) {
            let v = match off {
                reg::CHIP_CMD => v & !u64::from(CMD_RESET),
                reg::TX_CONFIG => (v & !u64::from(XID_MASK << XID_SHIFT)) | (self.get(off, 4) & u64::from(XID_MASK << XID_SHIFT)),
                reg::GPHY_OCP => v ^ u64::from(OCP_FLAG),
                reg::INTR_STATUS => 0,
                reg::PHY_STATUS => return,
                reg::TX_POLL => {
                    self.tx_polls.set(self.tx_polls.get() + 1);
                    0
                }
                _ => v,
            };
            self.bytes.borrow_mut()[off as usize..][..len].copy_from_slice(&v.to_le_bytes()[..len]);
        }
    }

    impl Mmio for &Chip {
        fn r8(&self, off: u32) -> u8 {
            self.get(off, 1) as u8
        }
        fn r16(&self, off: u32) -> u16 {
            self.get(off, 2) as u16
        }
        fn r32(&self, off: u32) -> u32 {
            self.get(off, 4) as u32
        }
        fn w8(&self, off: u32, v: u8) {
            self.put(off, 1, u64::from(v))
        }
        fn w16(&self, off: u32, v: u16) {
            self.put(off, 2, u64::from(v))
        }
        fn w32(&self, off: u32, v: u32) {
            self.put(off, 4, u64::from(v))
        }
    }

    struct Buf {
        bus: u64,
        bytes: RefCell<Vec<u8>>,
    }

    impl DmaMem for Buf {
        fn bus(&self) -> u64 {
            self.bus
        }
        fn len(&self) -> usize {
            self.bytes.borrow().len()
        }
        fn read(&self, off: usize, dst: &mut [u8]) {
            dst.copy_from_slice(&self.bytes.borrow()[off..off + dst.len()])
        }
        fn write(&self, off: usize, src: &[u8]) {
            self.bytes.borrow_mut()[off..off + src.len()].copy_from_slice(src)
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

    /// Buffers above 4 GiB, so both halves of a ring address are seen; refuses once `left`
    /// buffers were handed out.
    struct Dma {
        next_bus: u64,
        left: usize,
        live: Rc<Cell<i32>>,
    }

    impl Dma {
        fn new(left: usize) -> Self {
            Self { next_bus: 0x1_2340_0000, left, live: Rc::new(Cell::new(0)) }
        }
    }

    impl DmaAlloc for Dma {
        type Buf = Buf;
        fn alloc(&mut self, bytes: usize, _below_4g: bool) -> Result<Buf, HalError> {
            if self.left == 0 {
                return Err(HalError::OutOfMemory);
            }
            self.left -= 1;
            self.live.set(self.live.get() + 1);
            let bus = self.next_bus;
            self.next_bus += bytes.next_multiple_of(4096) as u64;
            Ok(Buf { bus, bytes: RefCell::new(vec![0u8; bytes]) })
        }
        fn free(&mut self, _buf: Buf) {
            self.live.set(self.live.get() - 1);
        }
    }

    /// Time passes only as the driver looks at it or waits.
    struct Ticks(Cell<u64>);

    impl Clock for Ticks {
        fn now_ns(&self) -> u64 {
            self.0.set(self.0.get() + 1_000);
            self.0.get()
        }
        fn wait(&self, ns: u64) {
            self.0.set(self.0.get() + ns);
        }
    }

    #[test]
    fn r8125_register_offsets_match_literals() {
        let offsets = [
            (reg::IDR0, 0x00),
            (reg::MAR0, 0x08),
            (reg::TNPDS_LO, 0x20),
            (reg::TNPDS_HI, 0x24),
            (reg::CHIP_CMD, 0x37),
            (reg::INTR_MASK, 0x38),
            (reg::INTR_STATUS, 0x3C),
            (reg::TX_CONFIG, 0x40),
            (reg::RX_CONFIG, 0x44),
            (reg::CFG9346, 0x50),
            (reg::PHY_STATUS, 0x6C),
            (reg::TX_POLL, 0x90),
            (reg::GPHY_OCP, 0xB8),
            (reg::RX_MAX_SIZE, 0xDA),
            (reg::CPLUS_CMD, 0xE0),
            (reg::INTR_MITIGATE, 0xE2),
            (reg::RDSAR_LO, 0xE4),
            (reg::RDSAR_HI, 0xE8),
            (reg::IDR_BACKUP, 0x19E0),
        ];
        for (i, (name, literal)) in offsets.into_iter().enumerate() {
            assert_eq!(name, literal, "register {i} of the table moved");
        }
        assert_eq!((CMD_RESET, CMD_RX_ENABLE, CMD_TX_ENABLE), (0x10, 0x08, 0x04), "the command bits");
        assert_eq!(
            INTR_RX_OK | INTR_RX_ERR | INTR_TX_OK | INTR_TX_ERR | INTR_RX_DESC_UNAVAIL | INTR_LINK_CHG | INTR_SYS_ERR,
            INTR_ENABLED,
            "the interrupt mask is the seven status bits the driver knows"
        );
        assert_eq!(INTR_ENABLED, 0x803F);
        assert_eq!(TX_CONFIG_VALUE, 0x0300_0700, "DMA burst 7, interframe gap 3");
        assert_eq!(RX_CONFIG_VALUE, 0x4000_070E, "my address, multicast and broadcast; DMA burst 7; fetch 8");
        assert_eq!((CFG9346_UNLOCK, CFG9346_LOCK), (0xC0, 0x00));
        assert_eq!((OCP_BMCR, OCP_ADV_2500, ADV_2500_FULL), (0xA400, 0xA5D4, 0x80), "standard PHY register 0, and the 2.5 Gb/s advertisement");
        assert_eq!((PHY_STATUS_FULL_DUPLEX, PHY_STATUS_LINK, PHY_STATUS_10M, PHY_STATUS_100M, PHY_STATUS_1000M, PHY_STATUS_2500M), (1, 2, 4, 8, 16, 1024));
        assert_eq!(MMIO_LEN, 0x19E6, "the mapped block reaches the backup station address");
    }

    #[test]
    fn r8125_desc_layout_and_ring_end() {
        assert_eq!((size_of::<Desc>(), offset_of!(Desc, opts1), offset_of!(Desc, opts2), offset_of!(Desc, addr)), (16, 0, 4, 8), "the descriptor is the device's 16 bytes");
        let desc = Desc { opts1: 0x8000_0800, opts2: 0x1122_3344, addr: 0x0102_0304_0506_0708 };
        let bytes = desc.to_le_bytes();
        assert_eq!(bytes, [0x00, 0x08, 0x00, 0x80, 0x44, 0x33, 0x22, 0x11, 8, 7, 6, 5, 4, 3, 2, 1], "little-endian on the wire");
        assert_eq!(Desc::from_le_bytes(bytes), desc, "the bytes read back as the descriptor");
        assert_eq!((DESC_OWN, RING_END, FIRST_FRAG, LAST_FRAG, RX_RES), (1 << 31, 1 << 30, 1 << 29, 1 << 28, 1 << 21));

        let chip = Chip::new(0x641, MAC, MAC);
        let mut dma = Dma::new(4);
        let mut nic = Nic::start(&chip, &mut dma, &Ticks(Cell::new(0))).expect("a known chip with a station address starts");
        assert_eq!(dma.live.get(), 4, "two rings and two buffer areas");
        assert_eq!((nic.mac(), nic.link()), (MAC, Link { up: true, mbps: 2500, full_duplex: true }));
        for slot in 0..RING_LEN {
            let d = slot * DESC_LEN;
            let end = if slot == RING_LEN - 1 { RING_END } else { 0 };
            assert_eq!(nic.rx_ring.r32(d), DESC_OWN | end | 2048, "receive descriptor {slot} is the device's, with a 2048-byte buffer");
            assert_eq!(nic.rx_ring.r64(d + 8), nic.rx_bufs.bus() + (slot * BUF_LEN) as u64, "receive descriptor {slot} names its own buffer");
            assert_eq!(nic.tx_ring.r32(d), end, "transmit descriptor {slot} is the driver's");
            assert_eq!(nic.tx_ring.r64(d + 8), nic.tx_bufs.bus() + (slot * BUF_LEN) as u64, "transmit descriptor {slot} names its own buffer");
        }
        assert_eq!(chip.get(reg::TNPDS_LO, 8), nic.tx_ring.bus(), "the transmit ring address, both halves");
        assert_eq!(chip.get(reg::RDSAR_LO, 8), nic.rx_ring.bus(), "the receive ring address, both halves");
        assert_eq!(chip.get(reg::INTR_MASK, 4), u64::from(INTR_ENABLED), "interrupts are on last");
        assert_eq!(chip.get(reg::CHIP_CMD, 1), u64::from(CMD_RX_ENABLE | CMD_TX_ENABLE));
        assert_eq!((chip.get(reg::RX_MAX_SIZE, 2), chip.get(reg::CFG9346, 1), chip.get(reg::MAR0, 8)), (1522, 0, u64::MAX), "frame limit, lock, multicast filter");
        assert_eq!(chip.get(reg::TX_CONFIG, 4), u64::from(TX_CONFIG_VALUE | 0x641 << XID_SHIFT), "the identity bits stay as the chip has them");

        // A short frame goes out padded to 60 bytes, in the descriptor after the last one sent.
        for round in 0..RING_LEN + 1 {
            let slot = round % RING_LEN;
            assert!(nic.send(&[0xAB; 42]), "frame {round} is taken");
            let opts1 = nic.tx_ring.r32(slot * DESC_LEN);
            assert_eq!(opts1, DESC_OWN | FIRST_FRAG | LAST_FRAG | if slot == RING_LEN - 1 { RING_END } else { 0 } | 60, "frame {round} is one whole 60-byte frame in descriptor {slot}");
            let mut sent = [0xFFu8; 60];
            nic.tx_bufs.read(slot * BUF_LEN, &mut sent);
            assert!(sent[..42] == [0xAB; 42] && sent[42..] == [0; 18], "frame {round} is padded with zeros");
            assert!(!nic.tx_idle(), "the device holds frame {round}");
            nic.tx_ring.w32(slot * DESC_LEN, opts1 & !DESC_OWN); // the device sent it
            assert!(nic.tx_idle(), "frame {round} came back");
        }
        assert_eq!(chip.tx_polls.get(), RING_LEN as u32 + 1, "one transmit poll per frame");
        assert!(!nic.send(&[]) && !nic.send(&[0; ETH_MAX_FRAME + 1]), "an empty or oversized frame is refused");
    }

    #[test]
    fn r8125_start_refuses_unknown_xid_and_bad_mac() {
        let clock = Ticks(Cell::new(0));
        let start = |chip: &Chip, buffers: usize| {
            let mut dma = Dma::new(buffers);
            let live = dma.live.clone();
            (Nic::start(chip, &mut dma, &clock).map(|nic| nic.mac()), live.get())
        };

        let unknown = Chip::new(0x688, MAC, MAC);
        assert_eq!(start(&unknown, 4), (Err(HalError::Unsupported), 0), "a chip outside the list is not driven");
        assert_eq!(xid(&&unknown), 0x688, "the refused chip can be named");
        assert_eq!(unknown.get(reg::CHIP_CMD, 1), 0, "a refused chip is not touched");

        for (bad, what) in [([0u8; 6], "all zero"), ([0x01, 0, 0x5E, 0, 0, 1], "multicast"), ([0xFF; 6], "broadcast")] {
            let chip = Chip::new(0x609, bad, bad);
            assert_eq!(start(&chip, 4), (Err(HalError::Corrupt), 0), "a station address that is {what} and no backup: no start, no memory kept");
            assert_eq!((chip.get(reg::CHIP_CMD, 1), chip.get(reg::INTR_MASK, 4), chip.get(reg::CFG9346, 1)), (0, 0, 0), "the refused chip is silent and locked");
        }

        let from_backup = Chip::new(0x609, [0; 6], MAC);
        assert_eq!(start(&from_backup, 4), (Ok(MAC), 4), "a chip without a station address takes its factory one");
        assert_eq!(from_backup.get(reg::IDR0, 6), from_backup.get(reg::IDR_BACKUP, 6), "the factory address is the one the chip filters on");

        let good = Chip::new(0x641, MAC, [0; 6]);
        assert_eq!(start(&good, 3), (Err(HalError::OutOfMemory), 0), "when the fourth buffer is refused, the three taken go back");
        assert_eq!(good.get(reg::CHIP_CMD, 1), 0, "and neither direction was switched on");

        // A chip that never finishes its reset: bounded, then refused.
        let stuck = Chip::new(0x641, MAC, MAC);
        struct Stuck<'a>(&'a Chip);
        impl Mmio for Stuck<'_> {
            fn r8(&self, off: u32) -> u8 {
                if off == reg::CHIP_CMD {
                    CMD_RESET
                } else {
                    (&self.0).r8(off)
                }
            }
            fn r16(&self, off: u32) -> u16 {
                (&self.0).r16(off)
            }
            fn r32(&self, off: u32) -> u32 {
                (&self.0).r32(off)
            }
            fn w8(&self, off: u32, v: u8) {
                (&self.0).w8(off, v)
            }
            fn w16(&self, off: u32, v: u16) {
                (&self.0).w16(off, v)
            }
            fn w32(&self, off: u32, v: u32) {
                (&self.0).w32(off, v)
            }
        }
        let before = clock.0.get();
        let mut dma = Dma::new(4);
        assert_eq!(Nic::start(Stuck(&stuck), &mut dma, &clock).err(), Some(HalError::Io), "a reset that does not end is an error");
        assert!(clock.0.get() - before >= RESET_NS && clock.0.get() - before < 2 * RESET_NS, "the reset wait is bounded at 100 ms");
        assert_eq!(dma.live.get(), 0, "no memory was taken for it");
    }
}
