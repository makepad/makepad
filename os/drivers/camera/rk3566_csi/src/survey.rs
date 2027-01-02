//! Gate 0: what the SoC's registers show before the driver writes anything.

use crate::regs::*;
use crate::{check_pad_voltage, check_power_domain, CameraError, CameraMmio};

/// Raw register values. Nothing was written to get them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Survey {
    /// CRU+0x188: the sources of aclk_vi and dclk_vicap.
    pub clksel_vi: u32,
    /// CRU+0x18c: the source and divider of the sensor's clock.
    pub clksel_cif_out: u32,
    /// SYS_GRF+0x340 and +0x344: the PHY's routing.
    pub vi_con: [u32; 2],
    /// PMU_GRF+0x140 and +0x144: the pad voltages.
    pub pad_voltage: [u32; 2],
    /// Whether VCCIO6 is at exactly 1.8 V. If not, no camera pin may be driven.
    pub pads: Result<(), CameraError>,
    pub phy: Result<PhySurvey, PhyUnread>,
}

/// The D-PHY as an earlier system left it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhySurvey {
    pub lane_enable: u32,
    pub clock_mode: u32,
    pub clock_lane_mode: u32,
    /// The settle values of the clock lane and of data lanes 0 and 1.
    pub settle: [u32; 3],
}

/// Why the D-PHY was left alone: reading it could have hung the bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhyUnread {
    /// PD_VI is off, or its bus is idle or asked to idle.
    PowerDomainOff,
    /// The PHY's bus clock is stopped, or the PHY is held in reset.
    ClockOrReset,
}

/// Reads the registers of gate 0. Needs no [`crate::Camera`], and may run while another system's camera
/// streams.
pub fn survey(io: &mut impl CameraMmio) -> Survey {
    Survey {
        clksel_vi: io.read32(CRU_CLKSEL_VI),
        clksel_cif_out: io.read32(CRU_CLKSEL_CIF_OUT),
        vi_con: [GRF_VI_CON0, GRF_VI_CON1].map(|address| io.read32(address)),
        pad_voltage: [PMU_GRF_VSEL_LOW, PMU_GRF_VSEL_3V3].map(|address| io.read32(address)),
        pads: check_pad_voltage(io),
        phy: survey_phy(io),
    }
}

fn survey_phy(io: &mut impl CameraMmio) -> Result<PhySurvey, PhyUnread> {
    check_power_domain(io).map_err(|_| PhyUnread::PowerDomainOff)?;
    if io.read32(CRU_GATE_PHY) & GATE_PHY != 0 || io.read32(CRU_RESET_PHY) & RESET_PHY != 0 {
        return Err(PhyUnread::ClockOrReset);
    }
    Ok(PhySurvey {
        lane_enable: io.read32(PHY_LANE_ENABLE),
        clock_mode: io.read32(PHY_CLOCK_MODE),
        clock_lane_mode: io.read32(PHY_CLOCK_LANE_MODE),
        settle: [PHY_SETTLE_CLOCK, PHY_SETTLE_DATA0, PHY_SETTLE_DATA1].map(|address| io.read32(address)),
    })
}
