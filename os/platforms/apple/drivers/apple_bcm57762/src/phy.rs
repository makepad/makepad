//! Clause 22 management of the integrated BCM57765 PHY on MDIO address 1.
use crate::{regs::*, wait_until, NetLink, PHY_ADDR};
use makepad_os_core::{
    drv::{Clock, Mmio},
    hal::HalError,
};

const BMCR: u8 = 0;
const BMSR: u8 = 1;
const ANAR: u8 = 4;
const GBCR: u8 = 9;
const AUX_STATUS: u8 = 0x19;
const AUTONEG: u16 = 1 << 12;
const RESTART: u16 = 1 << 9;
const POWER_DOWN: u16 = 1 << 11;
const ISOLATE: u16 = 1 << 10;
const LINK: u16 = 1 << 2;
// A frame at the default MDIO divider can take 1.5 ms on warm restart.
pub(super) const MDIO_BUSY_TIMEOUT_NS: u64 = 25_000_000;
const PHY_READY_TIMEOUT_NS: u64 = 100_000_000;

fn command(reg: u8, write: Option<u16>) -> u32 {
    let op = write.map_or(MI_READ, |data| MI_WRITE | u32::from(data));
    MI_BUSY | op | (u32::from(PHY_ADDR) << 21) | (u32::from(reg) << 16)
}

// A completed command with MI_READ_FAILED has no data. A busy timeout is an I/O error.
fn try_transfer(mmio: &impl Mmio, clock: &impl Clock, reg: u8, write: Option<u16>) -> Result<Option<u16>, HalError> {
    let ready = || mmio.r32(MAC_MI_COM) & MI_BUSY == 0;
    wait_until(clock, MDIO_BUSY_TIMEOUT_NS, 10_000, ready)?;
    mmio.w32(MAC_MI_COM, command(reg, write));
    wait_until(clock, MDIO_BUSY_TIMEOUT_NS, 10_000, ready)?;
    let result = mmio.r32(MAC_MI_COM);
    Ok((result & MI_READ_FAILED == 0).then_some(result as u16))
}

fn transfer(mmio: &impl Mmio, clock: &impl Clock, reg: u8, write: Option<u16>) -> Result<u16, HalError> {
    try_transfer(mmio, clock, reg, write)?.ok_or(HalError::Io)
}

pub(crate) fn init(mmio: &impl Mmio, clock: &impl Clock) -> Result<(), HalError> {
    // Take ownership from the hardware autopoller. Set the MDIO clock divider to its default.
    mmio.w32(MAC_MI_MODE, 0x000c_0000);
    crate::settle(clock, 80_000);
    // The integrated PHY can take several milliseconds to answer MDIO after a warm reset.
    let start = clock.now_ns();
    while try_transfer(mmio, clock, BMSR, None)?.is_none() {
        let remaining = PHY_READY_TIMEOUT_NS.saturating_sub(clock.now_ns().wrapping_sub(start));
        if remaining == 0 {
            return Err(HalError::Io);
        }
        crate::settle(clock, remaining.min(1_000_000));
    }

    let mut changed = false;
    for (reg, offer) in [(ANAR, 0x01e1), (GBCR, 1 << 9)] {
        let old = transfer(mmio, clock, reg, None)?;
        if old & offer != offer {
            transfer(mmio, clock, reg, Some(old | offer))?;
            changed = true;
        }
    }
    let old = transfer(mmio, clock, BMCR, None)?;
    if changed || old & (AUTONEG | POWER_DOWN | ISOLATE) != AUTONEG {
        transfer(mmio, clock, BMCR, Some((old & !(POWER_DOWN | ISOLATE)) | AUTONEG | RESTART))?;
    }
    Ok(())
}

enum LinkRead { Start, Latched, Current, Speed }

pub(crate) struct LinkPoll {
    read: LinkRead,
    issued_ns: u64,
}

impl LinkPoll {
    pub(crate) fn new(now_ns: u64) -> Self {
        Self { read: LinkRead::Start, issued_ns: now_ns }
    }

    /// Advance through ready results only. BMSR latches link loss until the first read.
    pub(crate) fn advance(&mut self, mmio: &impl Mmio, now_ns: u64) -> Result<Option<NetLink>, HalError> {
        loop {
            let value = mmio.r32(MAC_MI_COM);
            if value & MI_BUSY != 0 {
                if now_ns.wrapping_sub(self.issued_ns) >= MDIO_BUSY_TIMEOUT_NS {
                    return Err(HalError::Io);
                }
                return Ok(None);
            }
            if !matches!(self.read, LinkRead::Start) && value & MI_READ_FAILED != 0 {
                return Err(HalError::Io);
            }
            let (next, reg) = match self.read {
                LinkRead::Start => (LinkRead::Latched, BMSR),
                LinkRead::Latched => (LinkRead::Current, BMSR),
                LinkRead::Current if value as u16 & LINK == 0 => return Ok(Some(NetLink::default())),
                LinkRead::Current => (LinkRead::Speed, AUX_STATUS),
                LinkRead::Speed => return Ok(Some(decode_link(value as u16))),
            };
            mmio.w32(MAC_MI_COM, command(reg, None));
            self.read = next;
            self.issued_ns = now_ns;
        }
    }
}

pub(crate) fn read_link(mmio: &impl Mmio, clock: &impl Clock) -> Result<NetLink, HalError> {
    let mut poll = LinkPoll::new(clock.now_ns());
    loop {
        if let Some(link) = poll.advance(mmio, clock.now_ns())? { return Ok(link); }
        clock.wait(10_000);
    }
}

fn decode_link(aux: u16) -> NetLink {
    let (speed_mbps, full_duplex) = match (aux >> 8) & 7 {
        1 => (10, false),
        2 => (10, true),
        3 | 4 => (100, false),
        5 => (100, true),
        6 => (1000, false),
        7 => (1000, true),
        _ => return NetLink::default(),
    };
    NetLink { up: true, speed_mbps, full_duplex }
}

pub(crate) fn sync_mac(mmio: &impl Mmio, link: NetLink) {
    let port = if link.speed_mbps == 1000 { MAC_PORT_GMII } else { MAC_PORT_MII };
    let half = if link.up && !link.full_duplex { MAC_HALF_DUPLEX } else { 0 };
    let old = mmio.r32(MAC_MODE);
    let mode = (old & !(MAC_PORT_MASK | MAC_HALF_DUPLEX)) | port | half;
    if old != mode {
        mmio.w32(MAC_MODE, mode);
    }
}
