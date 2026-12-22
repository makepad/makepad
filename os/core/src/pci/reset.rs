// SPDX-License-Identifier: MIT OR Apache-2.0
//! PCIe handoff reset. See docs/hw-specs/x86-pci-assignment.md.
//! The caller owns the requester, its interrupt routes and the DMA fence.
#![forbid(unsafe_code)]

use super::*;
use crate::hal::HalError;

const CONTROL: u16 = 8;
const DEV_CAPS: u16 = 4;
const FLR: u32 = 1 << 28;
const PENDING: u32 = 1 << 21;
const BRIDGE_CONTROL: u16 = 0x3e;
const SECONDARY_RESET: u16 = 1 << 6;
const RECOVER_US: u64 = 100_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reset {
    Function,
    /// All affected functions must be held. The assertion interval is
    /// specific to the upstream bridge, separate from link recovery.
    SecondaryBus { assert_us: u64 },
}

fn express(cfg: &impl ConfigAccess) -> Result<u16, HalError> {
    let at = u16::from(find_cap(cfg, PCI_CAP_ID_EXP));
    if !(0x40..=0xec).contains(&at) { return Err(HalError::Unsupported); }
    Ok(at)
}

/// Only use the vendor's interval on the documented MCH PCIe ports.
/// The caller separately verifies topology, family and ownership.
pub fn bridge_assertion_us(port: &PciDeviceDesc) -> Option<u64> {
    let a = port.addr;
    if port.vendor_id != PCI_VENDOR_INTEL || a.bus != 0 || a.func != 0 || port.class != 6 || port.subclass != 4 {
        return None;
    }
    let d = u16::from(a.dev);
    ((matches!(d, 1..=9) && port.device_id == 0x4020 + d)
        || (matches!(d, 1..=7) && port.device_id == 0x3603 + d)).then_some(2_000)
}

impl Reset {
    /// A vendor-specific requirement to reset the whole bus overrides
    /// function-level reset support. No automatic retry on the larger scope.
    pub fn select(cfg: &impl ConfigAccess, require_bus: bool, exclusive_bridge_us: Option<u64>) -> Result<Self, HalError> {
        let cap = express(cfg)?;
        let features = cfg.read32(cap + DEV_CAPS);
        if features == u32::MAX { return Err(HalError::Io); }
        if !require_bus && features & FLR != 0 { return Ok(Self::Function); }
        let assert_us = exclusive_bridge_us.filter(|&us| us != 0).ok_or(HalError::Unsupported)?;
        Ok(Self::SecondaryBus { assert_us })
    }

    pub fn check_port(self, port: &impl ConfigAccess) -> Result<(), HalError> {
        if let Self::SecondaryBus { assert_us } = self {
            let link = express(port)?;
            let caps = port.read32(link + 12);
            let status = port.read16(link + 18);
            if assert_us == 0 || port.read16(BRIDGE_CONTROL) & SECONDARY_RESET != 0
                || read_bridge(port).is_none() || caps == u32::MAX || caps & (1 << 20) == 0
                || status == u16::MAX || status & (1 << 13) == 0 {
                return Err(HalError::Unsupported);
            }
        }
        Ok(())
    }

    /// The table and physical interrupts are already masked. Never restore
    /// bus mastering or issue a second reset when hardware stops responding.
    pub fn run<C: ConfigAccess>(self, cfg: &C, parent: Option<&C>,
        mut delay_us: impl FnMut(u64) -> bool) -> Result<(), HalError> {
        let id = cfg.read32(PCI_VENDOR_ID);
        let cap = express(cfg)?;
        let expected = PciSavedHeader::capture(cfg);
        if matches!(id as u16, 0 | 0xffff) || expected.command & (PCI_CMD_BUS_MASTER | 1) != 0
            || expected.command & PCI_CMD_INTX_DISABLE == 0 || cfg.read8(PCI_HEADER_TYPE) != 0 {
            return Err(HalError::InvalidArg);
        }
        let control = cfg.read32(cap + CONTROL);
        if control & PENDING != 0 { return Err(HalError::Io); }
        match self {
            Self::Function => {
                if Self::select(cfg, false, None)? != Self::Function { return Err(HalError::Unsupported); }
                // STATUS bits in the high word are write-one-to-clear.
                cfg.write32(cap + CONTROL, (control & 0x7fff) | (1 << 15));
                if !delay_us(RECOVER_US) { return Err(HalError::Io); }
            }
            Self::SecondaryBus { assert_us } => {
                let port = parent.ok_or(HalError::Unsupported)?;
                let link = express(port)?;
                let bridge = port.read16(BRIDGE_CONTROL);
                self.check_port(port)?;
                port.write16(BRIDGE_CONTROL, bridge | SECONDARY_RESET);
                let asserted = port.read16(BRIDGE_CONTROL) == bridge | SECONDARY_RESET;
                let held = delay_us(assert_us);
                // Even a failed clock or readback must release the reset line.
                port.write16(BRIDGE_CONTROL, bridge);
                if !asserted || !held || port.read16(BRIDGE_CONTROL) != bridge || !delay_us(RECOVER_US) {
                    return Err(HalError::Io);
                }
                let status = port.read16(link + 18);
                if status == u16::MAX || status & (1 << 13) == 0 || !delay_us(RECOVER_US) {
                    return Err(HalError::Io);
                }
            }
        }
        if cfg.read32(PCI_VENDOR_ID) != id || cfg.read8(PCI_HEADER_TYPE) != 0
            || cfg.read16(PCI_COMMAND) & PCI_CMD_BUS_MASTER != 0 || express(cfg)? != cap
            || cfg.read32(cap + CONTROL) & (PENDING | (1 << 15)) != 0 {
            return Err(HalError::Io);
        }
        if !finish_power_on(cfg, find_cap(cfg, PCI_CAP_ID_PM), &expected) || PciSavedHeader::capture(cfg) != expected {
            return Err(HalError::Io);
        }
        Ok(())
    }
}
