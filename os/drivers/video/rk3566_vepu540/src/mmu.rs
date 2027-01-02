//! Bypass of the encoder's two MMUs: with paging off, device addresses are physical.

use crate::regs::*;
use crate::{wait_until, VepuClock, VepuError, VepuMmio};

pub(crate) const MMUS: [u32; 2] = [MMU0, MMU1];

/// What one MMU showed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MmuState {
    pub status: u32,
    /// The page table address.
    pub table: u32,
    /// Means something only if `status` shows a fault.
    pub fault_address: u32,
}

impl MmuState {
    pub(crate) fn read(io: &mut impl VepuMmio, base: u32) -> Self {
        Self {
            status: io.read32(base + MMU_STATUS),
            table: io.read32(base + MMU_TABLE),
            fault_address: io.read32(base + MMU_FAULT_ADDRESS),
        }
    }

    /// Paging is off, and nothing is faulted or stalled.
    pub fn bypassed(self) -> bool {
        self.status & (MMU_PAGING | MMU_FAULT | MMU_STALLED) == 0
    }

    fn faulted(self) -> bool {
        self.status & MMU_FAULT != 0
    }
}

/// Turns paging off in both MMUs, with the encoder idle. Returns how they were found. After an error the
/// encoder must not be started.
pub(crate) fn bypass(io: &mut impl VepuMmio, clock: &mut impl VepuClock) -> Result<[MmuState; 2], VepuError> {
    let found = MMUS.map(|base| MmuState::read(io, base));
    for (index, base) in MMUS.into_iter().enumerate() {
        io.write32(base + MMU_INT_MASK, 0);
        if MmuState::read(io, base).faulted() {
            // It takes no stall while it holds a fault. What is wrong after this shows below.
            io.write32(base + MMU_COMMAND, MMU_CMD_RESET);
            wait_until(clock, || MmuState::read(io, base).bypassed());
        }
        if io.read32(base + MMU_STATUS) & MMU_PAGING != 0 {
            for (command, bit, expected) in [
                (MMU_CMD_STALL, MMU_STALLED, MMU_STALLED),
                (MMU_CMD_PAGING_OFF, MMU_PAGING, 0),
                (MMU_CMD_END_STALL, MMU_STALLED, 0),
            ] {
                io.write32(base + MMU_COMMAND, command);
                if !wait_until(clock, || io.read32(base + MMU_STATUS) & bit == expected) {
                    return Err(VepuError::Mmu { index, state: MmuState::read(io, base) });
                }
            }
        }
        let state = MmuState::read(io, base);
        let mask = io.read32(base + MMU_INT_MASK);
        if !state.bypassed() {
            return Err(VepuError::Mmu { index, state });
        }
        if mask != 0 {
            return Err(VepuError::Readback { address: base + MMU_INT_MASK, expected: 0, found: mask });
        }
    }
    Ok(found)
}

/// Fails if an MMU has faulted or left bypass.
pub(crate) fn check(io: &mut impl VepuMmio) -> Result<(), VepuError> {
    for (index, base) in MMUS.into_iter().enumerate() {
        let state = MmuState::read(io, base);
        if !state.bypassed() {
            return Err(VepuError::Mmu { index, state });
        }
    }
    Ok(())
}
