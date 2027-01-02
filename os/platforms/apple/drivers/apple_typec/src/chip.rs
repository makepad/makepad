//! Which chips have a documented port controller, and on which bus.

use crate::transport::Bus;

/// How far the register layout is proven for a chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Evidence {
    /// Taken from the TI manual. No probe on this chip has confirmed it.
    Provisional,
    /// Every field followed a known attachment on this chip.
    Verified,
}

pub(crate) struct ChipProfile {
    pub chip_id: u32,
    pub bus: Bus,
    pub evidence: Evidence,
}

const fn provisional(chip_id: u32, bus: Bus) -> ChipProfile {
    ChipProfile { chip_id, bus, evidence: Evidence::Provisional }
}

/// Only chips the hardware paper names with a bus. There is no default row.
const CHIPS: &[ChipProfile] = &[
    provisional(0x8103, Bus::I2c),
    provisional(0x8112, Bus::I2c),
    provisional(0x8122, Bus::I2c),
    provisional(0x6030, Bus::Spmi),
    provisional(0x6031, Bus::Spmi),
    provisional(0x8132, Bus::Spmi),
];

pub(crate) fn profile(chip_id: u32) -> Option<&'static ChipProfile> {
    CHIPS.iter().find(|chip| chip.chip_id == chip_id)
}
