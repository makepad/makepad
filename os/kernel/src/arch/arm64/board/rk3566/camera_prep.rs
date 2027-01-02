//! What the loader left of the camera's path, by reads alone, before a driver may turn any of it on:
//! rk3566.rk3566-csi-gc2093 "Power, clocks and resets". The PMU and the CRU tell it. The capture
//! blocks, the ISP and the PHY are not read, and the sensor is not spoken to.
#![forbid(unsafe_code)]

use super::{cru::{Block, Cru, CRU, PMU}, wiring::CAMERA_BUS};
use core::fmt;
use makepad_os_rk3399_soc::{i2c::CON, mmio::MmioSpace};

/// PD_VI in the PMU's power state and power gate, 1 for off.
const VI_POWER: u32 = 1 << 6;
/// Its bus in the idle registers.
const VI_IDLE: u32 = 1 << 3;
/// The gates of the VI bus, in `gates[0]`, and of the CSI host, in `gates[1]`.
const VI_BUS_GATES: u32 = 0x3f;
const CSI_GATE: u32 = 1 << 4;
/// The resets of the VI bus and the CSI host, in `resets[0]`.
const VI_BUS_RESETS: u32 = 0b111;
const CSI_RESET: u32 = 1 << 15;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CameraPrep {
    /// The PMU's power state and software power gate.
    pub power: [u32; 2],
    /// The PMU's bus idle request, acknowledge and state.
    pub idle: [u32; 3],
    /// Clock selects of the VI bus and capture, and of the sensor's clock.
    pub selects: [u32; 2],
    /// Clock gates: the VI bus and capture, the CSI host and the sensor's clock, the PHY's bus. The
    /// place of the ISP's own gates is not known.
    pub gates: [u32; 3],
    /// Resets: the VI bus, capture and CSI host, the PHY's bus.
    pub resets: [u32; 2],
    pub i2c2_clocked: bool,
    pub i2c2_held: bool,
    /// I2C2's control register. `None`: without a clock or in reset it is not read.
    pub i2c2_con: Option<u32>,
}

/// Writes nothing.
pub fn survey(io: &impl MmioSpace) -> CameraPrep {
    let cru = Cru::new(io);
    let read = |base: u64| move |off: u64| io.read32(base + off);
    CameraPrep {
        power: [0x98, 0xa0].map(read(PMU)),
        idle: [0x50, 0x60, 0x68].map(read(PMU)),
        selects: [0x188, 0x18c].map(read(CRU)),
        gates: [0x348, 0x34c, 0x384].map(read(CRU)),
        resets: [0x43c, 0x46c].map(read(CRU)),
        i2c2_clocked: cru.is_enabled(Block::I2c(2)) == Ok(true),
        i2c2_held: cru.is_held(Block::I2c(2)) != Ok(false),
        i2c2_con: cru.is_running(Block::I2c(2)).then(|| io.read32(CAMERA_BUS + CON)),
    }
}

impl CameraPrep {
    /// The domain is on and nobody has asked to gate it.
    pub fn is_vi_on(&self) -> bool { (self.power[0] | self.power[1]) & VI_POWER == 0 }
    /// Its bus is idle, or has agreed to be.
    pub fn is_vi_bus_idle(&self) -> bool { (self.idle[1] | self.idle[2]) & VI_IDLE != 0 }
    pub fn is_csi_clocked(&self) -> bool { self.gates[0] & VI_BUS_GATES == 0 && self.gates[1] & CSI_GATE == 0 }
    pub fn is_csi_held(&self) -> bool { self.resets[0] & (VI_BUS_RESETS | CSI_RESET) != 0 }
}

/// As in the other surveys, `gate=true` is a clock that runs and `reset=true` a block held in reset.
impl fmt::Display for CameraPrep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "pd_vi_on={} vi_bus_idle={} i2c2_gate={} i2c2_reset={} csi_gate={} csi_reset={} i2c2_con=", self.is_vi_on(), self.is_vi_bus_idle(),
            self.i2c2_clocked, self.i2c2_held, self.is_csi_clocked(), self.is_csi_held())?;
        match self.i2c2_con {
            Some(con) => write!(f, "{con:08x}")?,
            None => f.write_str("unread")?,
        }
        write!(f, " power_raw={:x?} idle_raw={:x?} clk_sel_raw={:x?} clk_gate_raw={:x?} softrst_raw={:x?}", self.power, self.idle, self.selects, self.gates, self.resets)
    }
}
