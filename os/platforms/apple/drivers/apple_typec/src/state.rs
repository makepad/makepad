//! From one set of registers to one port state.

use crate::regs::{CableGeneration, CableSpeed, Connection, Orientation, PortRegisters};

/// DisplayPort pin assignments in use on USB-C.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinAssignment {
    C,
    D,
    E,
}

impl PinAssignment {
    /// D leaves the other two lanes to USB 3.
    pub const fn display_port_lanes(self) -> u8 {
        match self {
            Self::C | Self::E => 4,
            Self::D => 2,
        }
    }
}

/// This port's side of the DisplayPort link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DpRole {
    Source,
    Sink,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortState {
    /// Nothing attached, or nothing that can be trusted: see [`crate::Observation::fault`].
    Disconnected,
    /// Something is attached in a mode this crate must not name.
    Unknown(UnknownReason),
    Usb2,
    Usb3 {
        orientation: Orientation,
        gen2: bool,
    },
    DisplayPort {
        pin_assignment: PinAssignment,
        orientation: Orientation,
        role: DpRole,
    },
    Thunderbolt {
        orientation: Orientation,
        /// `None` for a reserved value.
        cable_speed: Option<CableSpeed>,
        /// `None` for a reserved value.
        cable_generation: Option<CableGeneration>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnknownReason {
    AudioAccessory,
    DebugAccessory,
    ReservedConnection,
    /// Attached without a data mode: a charger, or negotiation still running.
    NoDataMode,
    /// These undocumented data status bits are set. USB4 may appear here.
    ReservedDataBits(u32),
    /// Pin assignment A, B or F.
    UnsupportedPinAssignment,
}

/// Two registers, or two fields, that cannot both be right.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Contradiction {
    PlugAndConnection,
    /// Data or power is reported without a partner, or a partner without power status.
    PartnerAndStatus,
    DataConnectionAndModes,
    Orientation,
    DataRole,
    PowerRole,
    /// More than one of DisplayPort, Thunderbolt and, beside Thunderbolt, native USB 3.
    ExclusiveModes,
    /// Data status names an alternate mode that its own status register does not confirm.
    ModeNotEntered,
    InvalidPinAssignment,
}

fn require(consistent: bool, otherwise: Contradiction) -> Result<(), Contradiction> {
    if consistent { Ok(()) } else { Err(otherwise) }
}

/// Every consistency check comes before the first attached state.
pub(crate) fn classify(regs: &PortRegisters) -> Result<PortState, Contradiction> {
    let PortRegisters { status, power, display_port, thunderbolt, data } = *regs;

    let connection = status.connection();
    let partner = match connection {
        Connection::None | Connection::PortDisabled | Connection::CableOnly => false,
        Connection::AudioAccessory
        | Connection::DebugAccessory
        | Connection::Reserved
        | Connection::Partner
        | Connection::PartnerWithPoweredCable => true,
    };
    if partner {
        require(status.plug_present(), Contradiction::PlugAndConnection)?;
    } else {
        require(!status.plug_present() || connection != Connection::None, Contradiction::PlugAndConnection)?;
        require(data.0 == 0 && !power.connected(), Contradiction::PartnerAndStatus)?;
        return Ok(PortState::Disconnected);
    }

    // The low bit says whether any other bit is set.
    require(data.connected() == (data.0 >> 1 != 0), Contradiction::DataConnectionAndModes)?;
    if data.connected() {
        require(data.orientation() == status.orientation(), Contradiction::Orientation)?;
        require(data.data_role() == status.data_role(), Contradiction::DataRole)?;
    }
    let alternate_mode = data.display_port() || data.thunderbolt();
    if alternate_mode {
        require(!(data.display_port() && data.thunderbolt()), Contradiction::ExclusiveModes)?;
        require(!(data.thunderbolt() && data.usb3()), Contradiction::ExclusiveModes)?;
        require(!(display_port.mode_active() && thunderbolt.mode_active()), Contradiction::ExclusiveModes)?;
        let entered = if data.display_port() {
            display_port.partner_detected() && display_port.mode_active()
        } else {
            thunderbolt.partner_detected() && thunderbolt.mode_active()
        };
        require(entered, Contradiction::ModeNotEntered)?;
    }

    match connection {
        Connection::AudioAccessory => return Ok(PortState::Unknown(UnknownReason::AudioAccessory)),
        Connection::DebugAccessory => return Ok(PortState::Unknown(UnknownReason::DebugAccessory)),
        Connection::Reserved => return Ok(PortState::Unknown(UnknownReason::ReservedConnection)),
        _ => {}
    }
    require(power.connected(), Contradiction::PartnerAndStatus)?;
    require(power.role() == status.power_role(), Contradiction::PowerRole)?;

    let orientation = data.orientation();
    let pin_assignment = if data.display_port() { Some(pin_assignment(regs)?) } else { None };
    if data.reserved() != 0 {
        return Ok(PortState::Unknown(UnknownReason::ReservedDataBits(data.reserved())));
    }
    Ok(match pin_assignment {
        Some(Some(pin_assignment)) => PortState::DisplayPort {
            pin_assignment,
            orientation,
            role: if data.display_port_sink() { DpRole::Sink } else { DpRole::Source },
        },
        Some(None) => PortState::Unknown(UnknownReason::UnsupportedPinAssignment),
        None if data.thunderbolt() => PortState::Thunderbolt {
            orientation,
            cable_speed: data.cable_speed(),
            cable_generation: data.cable_generation(),
        },
        None if data.usb3() => PortState::Usb3 { orientation, gen2: data.usb3_gen2() },
        None if data.usb2() => PortState::Usb2,
        None => PortState::Unknown(UnknownReason::NoDataMode),
    })
}

/// `None` for assignments A, B and F.
fn pin_assignment(regs: &PortRegisters) -> Result<Option<PinAssignment>, Contradiction> {
    match (regs.data.pin_group(), regs.data.usb3(), regs.data.display_port_sink()) {
        (0, false, _) => Ok(Some(PinAssignment::E)),
        (1, false, _) => Ok(Some(PinAssignment::C)),
        (1, true, _) => Ok(Some(PinAssignment::D)),
        (0, true, false) | (2, _, _) => Ok(None),
        _ => Err(Contradiction::InvalidPinAssignment),
    }
}
