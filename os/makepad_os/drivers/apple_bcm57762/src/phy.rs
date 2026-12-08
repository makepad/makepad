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

fn transfer(mmio: &impl Mmio, clock: &impl Clock, reg: u8, write: Option<u16>) -> Result<u16, HalError> {
    let ready = || mmio.r32(MAC_MI_COM) & MI_BUSY == 0;
    wait_until(clock, 1_000_000, 10_000, ready)?;
    let op = write.map_or(MI_READ, |data| MI_WRITE | u32::from(data));
    mmio.w32(MAC_MI_COM, MI_BUSY | op | (u32::from(PHY_ADDR) << 21) | (u32::from(reg) << 16));
    wait_until(clock, 1_000_000, 10_000, ready)?;
    let result = mmio.r32(MAC_MI_COM);
    if result & MI_READ_FAILED != 0 {
        Err(HalError::Io)
    } else {
        Ok(result as u16)
    }
}

pub(crate) fn init(mmio: &impl Mmio, clock: &impl Clock) -> Result<(), HalError> {
    // Take ownership from the hardware autopoller. Set the MDIO clock divider to its default.
    mmio.w32(MAC_MI_MODE, 0x000c_0000);
    crate::settle(clock, 80_000);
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

pub(crate) fn read_link(mmio: &impl Mmio, clock: &impl Clock) -> Result<NetLink, HalError> {
    // BMSR link is latched low. The second sample reflects the current carrier.
    transfer(mmio, clock, BMSR, None)?;
    if transfer(mmio, clock, BMSR, None)? & LINK == 0 {
        return Ok(NetLink::default());
    }
    let aux = transfer(mmio, clock, AUX_STATUS, None)?;
    let (speed_mbps, full_duplex) = match (aux >> 8) & 7 {
        1 => (10, false),
        2 => (10, true),
        3 | 4 => (100, false),
        5 => (100, true),
        6 => (1000, false),
        7 => (1000, true),
        _ => return Ok(NetLink::default()),
    };
    Ok(NetLink { up: true, speed_mbps, full_duplex })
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
