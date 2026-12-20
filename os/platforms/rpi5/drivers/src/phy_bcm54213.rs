//! Clause 22 management and BCM54213PE negotiation per docs/hw-specs/rpi5-rp1-io.md §4.3.

use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_core::hal::HalError;
use makepad_os_core::net_proto::NetLink;

use crate::gem_eth::reg::{MAN, NCFGR, NCR, NSR};

pub(crate) const MPE: u32 = 1 << 4;
const CLK_MASK: u32 = 7 << 18;

/// Exclusive use of the management port is required across shadow selection and access.
pub struct Mdio<'a, M, C> {
    gem: &'a M,
    clock: &'a C,
}

impl<'a, M: Mmio, C: Clock> Mdio<'a, M, C> {
    pub fn enable(gem: &'a M, clock: &'a C, pclk_hz: u32) -> Result<Self, HalError> {
        let divisors = [8, 16, 32, 48, 64, 96, 128, 224];
        let Some(clk) = divisors.iter().position(|&d| pclk_hz != 0 && pclk_hz <= d * 2_500_000) else {
            return Err(HalError::InvalidArg);
        };
        gem.w32(NCFGR, (gem.r32(NCFGR) & !CLK_MASK) | (clk as u32) << 18);
        gem.w32(NCR, gem.r32(NCR) | MPE);
        Ok(Self::active(gem, clock))
    }

    pub(crate) fn active(gem: &'a M, clock: &'a C) -> Self {
        Self { gem, clock }
    }

    fn wait_idle(&self) -> Result<(), HalError> {
        let deadline = self.clock.now_ns().saturating_add(1_000_000);
        loop {
            let status = self.gem.r32(NSR);
            if status == u32::MAX {
                return Err(HalError::Io);
            }
            if status & (1 << 2) != 0 {
                return Ok(());
            }
            if self.clock.now_ns() >= deadline {
                return Err(HalError::Io);
            }
            self.clock.wait(1_000);
        }
    }

    fn transfer(&mut self, phy: u8, reg: u8, data: Option<u16>) -> Result<(), HalError> {
        if phy > 31 || reg > 31 {
            return Err(HalError::InvalidArg);
        }
        self.wait_idle()?;
        let op = if data.is_some() { 1 } else { 2 };
        let frame = (1 << 30) | (op << 28) | (u32::from(phy) << 23) | (u32::from(reg) << 18)
            | (2 << 16) | u32::from(data.unwrap_or(0));
        self.gem.w32(MAN, frame);
        self.wait_idle()
    }

    pub fn read(&mut self, phy: u8, reg: u8) -> Result<u16, HalError> {
        self.transfer(phy, reg, None)?;
        Ok(self.gem.r32(MAN) as u16)
    }

    pub fn write(&mut self, phy: u8, reg: u8, value: u16) -> Result<(), HalError> {
        self.transfer(phy, reg, Some(value))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bcm54213 {
    addr: u8,
}

impl Bcm54213 {
    /// A failed probe leaves GPIOs alone. Only the board knows the reset pin.
    pub fn probe(bus: &mut Mdio<'_, impl Mmio, impl Clock>) -> Result<Self, HalError> {
        let mut error = HalError::NotFound;
        for addr in [1, 0].into_iter().chain(2..=31) {
            let id = bus.read(addr, 2)?;
            if id == 0x600d && bus.read(addr, 3)? & 0xfff0 == 0x84a0 {
                return Ok(Self { addr });
            }
            if id != u16::MAX {
                // A responding device of unknown type must not trigger board reset.
                error = HalError::Unsupported;
            }
        }
        Err(error)
    }

    pub fn address(self) -> u8 {
        self.addr
    }

    /// Preserve strap/EEPROM settings outside the two delay bits.
    pub fn configure_rgmii_id(self, bus: &mut Mdio<'_, impl Mmio, impl Clock>) -> Result<(), HalError> {
        let a = self.addr;
        bus.write(a, 0x18, 0x7007)?;
        let rx = bus.read(a, 0x18)?;
        if rx == u16::MAX {
            return Err(HalError::Io);
        }
        if rx & 0x0100 == 0 {
            bus.write(a, 0x18, rx | 0x8107)?;
        }
        bus.write(a, 0x1c, 0x0c00)?;
        let tx = bus.read(a, 0x1c)?;
        if tx == u16::MAX {
            return Err(HalError::Io);
        }
        if tx & 0x0200 == 0 {
            bus.write(a, 0x1c, (tx & 0x03ff) | 0x8e00)?;
        }
        Ok(())
    }

    pub fn restart_autoneg(self, bus: &mut Mdio<'_, impl Mmio, impl Clock>) -> Result<(), HalError> {
        let a = self.addr;
        let anar = bus.read(a, 4)?;
        let gbcr = bus.read(a, 9)?;
        let bmcr = bus.read(a, 0)?;
        if [anar, gbcr, bmcr].contains(&u16::MAX) || bmcr & (1 << 15) != 0 {
            return Err(HalError::Io);
        }
        bus.write(a, 4, anar | 0x01e0)?;
        bus.write(a, 9, gbcr | (1 << 9))?;
        bus.write(a, 0, bmcr | (1 << 12) | (1 << 9))
    }

    /// A single observation, including the latch-low read. Never waits for a cable.
    pub fn link(self, bus: &mut Mdio<'_, impl Mmio, impl Clock>) -> Result<NetLink, HalError> {
        let a = self.addr;
        bus.read(a, 1)?;
        let status = bus.read(a, 1)?;
        if status == u16::MAX {
            return Err(HalError::Io);
        }
        if status & 0x24 != 0x24 {
            return Ok(NetLink::default());
        }
        let aux = bus.read(a, 0x19)?;
        if aux == u16::MAX {
            return Err(HalError::Io);
        }
        if aux & 4 == 0 {
            return Ok(NetLink::default());
        }
        let (speed_mbps, full_duplex) = match (aux >> 8) & 7 {
            7 => (1000, true),
            6 => (1000, false),
            5 => (100, true),
            3 => (100, false),
            2 => (10, true),
            1 => (10, false),
            _ => return Err(HalError::Io),
        };
        Ok(NetLink { up: true, speed_mbps, full_duplex })
    }
}
