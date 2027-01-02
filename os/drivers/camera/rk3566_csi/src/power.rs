//! The power domain of the VICAP, the CSI host and the ISP: PD_VI.

use crate::regs::*;
use crate::{check_power_domain, set_masked, wait_bits, write_masked, CameraError, CameraMmio};

/// 1 ms for each state, [`crate::STATE_POLL_US`] apart.
const POLLS: u32 = 10;

fn wait(io: &mut impl CameraMmio, address: u32, mask: u32, value: u32) -> Result<(), CameraError> {
    wait_bits(io, address, mask, value, POLLS).map_err(|found| CameraError::PowerState { address, found })
}

/// Writes nothing if the domain is already in use.
pub(crate) fn up(io: &mut impl CameraMmio) -> Result<(), CameraError> {
    if check_power_domain(io).is_ok() {
        return Ok(());
    }
    // The handshake gets its bus clocks first.
    set_masked(io, CRU_GATE_VI, GATE_VI_BUS, 0)?;
    set_masked(io, PMU_PWR_GATE, PD_VI_OFF, 0)?;
    wait(io, PMU_PWR_DOMAIN_STATUS, PD_VI_OFF, 0)?;
    set_masked(io, PMU_BUS_IDLE_REQUEST, PD_VI_BUS_IDLE, 0)?;
    wait(io, PMU_BUS_IDLE_ACK, PD_VI_BUS_IDLE, 0)?;
    wait(io, PMU_BUS_IDLE_STATE, PD_VI_BUS_IDLE, 0)?;
    check_power_domain(io)
}

/// A bus that does not go idle keeps its power, and the request is withdrawn.
pub(crate) fn down(io: &mut impl CameraMmio) -> Result<(), CameraError> {
    if io.read32(PMU_PWR_GATE) & io.read32(PMU_PWR_DOMAIN_STATUS) & PD_VI_OFF != 0 {
        return Ok(());
    }
    set_masked(io, CRU_GATE_VI, GATE_VI_BUS, 0)?;
    if let Err(error) = idle_bus(io) {
        write_masked(io, PMU_BUS_IDLE_REQUEST, PD_VI_BUS_IDLE, 0);
        return Err(error);
    }
    set_masked(io, PMU_PWR_GATE, PD_VI_OFF, PD_VI_OFF)?;
    wait(io, PMU_PWR_DOMAIN_STATUS, PD_VI_OFF, PD_VI_OFF)
}

fn idle_bus(io: &mut impl CameraMmio) -> Result<(), CameraError> {
    set_masked(io, PMU_BUS_IDLE_REQUEST, PD_VI_BUS_IDLE, PD_VI_BUS_IDLE)?;
    wait(io, PMU_BUS_IDLE_ACK, PD_VI_BUS_IDLE, PD_VI_BUS_IDLE)?;
    wait(io, PMU_BUS_IDLE_STATE, PD_VI_BUS_IDLE, PD_VI_BUS_IDLE)
}
