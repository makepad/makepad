//! The parts of an Intel Q35 board that a UEFI firmware looks for: a host bridge that moves the
//! ECAM window, and the bridge at `00:1f.0` that holds the power management ports.
//!
//! The firmware picks its timer, reset and interrupt code by the host bridge's id. It finds the
//! power management ports enabled, where [`crate::boot_linux`] has them on every machine.

use super::{update, CLASS_HOST_BRIDGE, HOST_BRIDGE_VENDOR};
use crate::boot_linux::PM1A_EVT_PORT;
use crate::boot_uefi::BOARD_START;
use crate::guest_mem::{RamLayout, ECAM_BASE, ECAM_SIZE, HIGH_RAM_START};
use crate::snapshot::{SaveState, SnapError, StateReader};
use std::ops::Range;

const HOST_BRIDGE: u32 = 0x29C0 << 16 | HOST_BRIDGE_VENDOR as u32;
const LPC_BRIDGE: u32 = 0x2918 << 16 | HOST_BRIDGE_VENDOR as u32;
const CLASS_ISA_BRIDGE: u32 = 0x0601_0000;
pub(super) const LPC_DEVICE: u32 = 0x1F;

/// The host bridge's ECAM register: the window's address and an enable bit.
const ECAM: u32 = 0x60;
const ECAM_ENABLE: u64 = 1;
const ECAM_ADDRESS: u64 = (1 << 36) - ECAM_SIZE;

pub(super) struct Q35 {
    ecam: u64,
    ram: RamLayout,
}

impl SaveState for Q35 {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        self.ecam.save(out)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        self.ecam.load(r)?;
        if self.ecam & !(ECAM_ADDRESS | ECAM_ENABLE) != 0 {
            return Err(SnapError::Invalid);
        }
        Ok(())
    }
}

impl Q35 {
    pub fn new(ram: RamLayout) -> Self {
        Self { ecam: ECAM_BASE | ECAM_ENABLE, ram }
    }

    /// What nothing on the bus may cover: RAM, and the board's own devices and flash.
    pub fn fixed(&self) -> [Range<u64>; 3] {
        [0..self.ram.low_end, BOARD_START..HIGH_RAM_START, HIGH_RAM_START..HIGH_RAM_START + self.ram.high_len]
    }

    pub fn ecam_window(&self) -> Option<Range<u64>> {
        self.ecam_base().map(|base| base..base + ECAM_SIZE)
    }

    /// The ECAM window's address, unless it is off.
    pub fn ecam_base(&self) -> Option<u64> {
        (self.ecam & ECAM_ENABLE != 0).then_some(self.ecam & ECAM_ADDRESS)
    }

    pub fn ecam_offset(&self, gpa: u64) -> Option<u64> {
        gpa.checked_sub(self.ecam_base()?).filter(|&offset| offset < ECAM_SIZE)
    }

    pub fn host_dword(&self, reg: u32) -> u32 {
        match reg & !3 {
            0x00 | 0x2C => HOST_BRIDGE,
            0x08 => CLASS_HOST_BRIDGE | 0x02,
            ECAM => self.ecam as u32,
            0x64 => (self.ecam >> 32) as u32,
            _ => 0,
        }
    }

    /// The bridge as a configuration write would leave it.
    pub fn written(&self, reg: u32, size: u8, value: u32) -> Self {
        let mut ecam = self.ecam;
        if matches!(reg, ECAM | 0x64) && size == 4 {
            update(&mut ecam, reg != ECAM, size, value.into());
        }
        Self { ecam: ecam & (ECAM_ADDRESS | ECAM_ENABLE), ram: self.ram }
    }

    /// The bridge at `00:1f.0`. Nothing in it can change.
    pub fn lpc_dword(reg: u32) -> u32 {
        const DECODES_PORTS_AND_MEMORY: u32 = 0b111;
        const PORT_BAR: u32 = 1;
        const PM_PORTS_ENABLED: u32 = 1 << 7;
        match reg & !3 {
            0x00 | 0x2C => LPC_BRIDGE,
            0x04 => DECODES_PORTS_AND_MEMORY,
            0x08 => CLASS_ISA_BRIDGE | 0x02,
            0x40 => PM1A_EVT_PORT as u32 | PORT_BAR,
            0x44 => PM_PORTS_ENABLED,
            _ => 0,
        }
    }
}
