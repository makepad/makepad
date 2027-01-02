//! Register numbers, lengths and fields. All bit positions of the crate are in this file.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Register {
    Mode,
    Status,
    PowerStatus,
    DpStatus,
    ThunderboltStatus,
    DataStatus,
}

impl Register {
    pub(crate) const fn number(self) -> u8 {
        match self {
            Self::Mode => 0x03,
            Self::Status => 0x1a,
            Self::PowerStatus => 0x3f,
            Self::DpStatus => 0x58,
            Self::ThunderboltStatus => 0x59,
            Self::DataStatus => 0x5f,
        }
    }
}

const fn bit(value: u32, position: u32) -> bool {
    value >> position & 1 != 0
}

const fn field(value: u32, low: u32, width: u32) -> u32 {
    value >> low & ((1 << width) - 1)
}

/// What the controller firmware is doing. Only [`Mode::App`] gives meaningful status registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    App,
    Boot,
    SelfTest,
    /// Simulating a disconnect.
    Disconnect,
    Other([u8; 4]),
}

impl Mode {
    pub fn from_bytes(bytes: [u8; 4]) -> Self {
        match &bytes {
            b"APP " => Self::App,
            b"BOOT" => Self::Boot,
            b"BIST" => Self::SelfTest,
            b"DISC" => Self::Disconnect,
            _ => Self::Other(bytes),
        }
    }
}

/// Which CC pin the plug uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Orientation {
    /// CC1, or not known.
    Normal,
    /// CC2.
    Flipped,
}

impl Orientation {
    const fn from_bit(flipped: bool) -> Self {
        if flipped { Self::Flipped } else { Self::Normal }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerRole {
    Sink,
    Source,
}

/// This port's USB data role: DFP is the host side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataRole {
    Dfp,
    Ufp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Connection {
    None,
    PortDisabled,
    AudioAccessory,
    DebugAccessory,
    /// A powered cable without a partner.
    CableOnly,
    Reserved,
    Partner,
    PartnerWithPoweredCable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vbus {
    Safe0V,
    Safe5V,
    Negotiated,
    OutOfRange,
}

/// Register 0x1a.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status(pub u32);

impl Status {
    pub const fn plug_present(self) -> bool {
        bit(self.0, 0)
    }

    pub const fn connection(self) -> Connection {
        match field(self.0, 1, 3) {
            0 => Connection::None,
            1 => Connection::PortDisabled,
            2 => Connection::AudioAccessory,
            3 => Connection::DebugAccessory,
            4 => Connection::CableOnly,
            6 => Connection::Partner,
            7 => Connection::PartnerWithPoweredCable,
            _ => Connection::Reserved,
        }
    }

    pub const fn orientation(self) -> Orientation {
        Orientation::from_bit(bit(self.0, 4))
    }

    pub const fn power_role(self) -> PowerRole {
        if bit(self.0, 5) { PowerRole::Source } else { PowerRole::Sink }
    }

    pub const fn data_role(self) -> DataRole {
        if bit(self.0, 6) { DataRole::Dfp } else { DataRole::Ufp }
    }

    pub const fn vconn_enabled(self) -> bool {
        bit(self.0, 7)
    }

    pub const fn overcurrent(self) -> bool {
        bit(self.0, 16)
    }

    pub const fn vbus(self) -> Vbus {
        match field(self.0, 20, 2) {
            0 => Vbus::Safe0V,
            1 => Vbus::Safe5V,
            2 => Vbus::Negotiated,
            _ => Vbus::OutOfRange,
        }
    }

    /// Plug, connection, orientation and roles: the part that must hold still while the other
    /// registers are read. VBUS and the switch states may move under a stable connection.
    pub(crate) const fn attachment(self) -> u32 {
        field(self.0, 0, 7)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeCCurrent {
    UsbDefault,
    Ma1500,
    Ma3000,
    PdContract,
}

/// Register 0x3f. The other fields mean nothing while [`Self::connected`] is false.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PowerStatus(pub u16);

impl PowerStatus {
    pub const fn connected(self) -> bool {
        bit(self.0 as u32, 0)
    }

    pub const fn role(self) -> PowerRole {
        if bit(self.0 as u32, 1) { PowerRole::Sink } else { PowerRole::Source }
    }

    pub const fn current(self) -> TypeCCurrent {
        match field(self.0 as u32, 2, 2) {
            0 => TypeCCurrent::UsbDefault,
            1 => TypeCCurrent::Ma1500,
            2 => TypeCCurrent::Ma3000,
            _ => TypeCCurrent::PdContract,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CableSpeed {
    /// A USB 3.1 Gen 1 cable, good for 10 Gb/s Thunderbolt.
    Usb3Gen1,
    Gbps10,
    Gbps10And20,
}

/// The Thunderbolt signalling generation the cable supports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CableGeneration {
    Third,
    Fourth,
}

/// Register 0x5f.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataStatus(pub u32);

impl DataStatus {
    /// Bits 12 to 15, 19, 21, 22, 30 and 31.
    const RESERVED: u32 = 0xc068_f000;

    pub const fn connected(self) -> bool {
        bit(self.0, 0)
    }

    pub const fn orientation(self) -> Orientation {
        Orientation::from_bit(bit(self.0, 1))
    }

    pub const fn active_cable(self) -> bool {
        bit(self.0, 2)
    }

    pub const fn overcurrent(self) -> bool {
        bit(self.0, 3)
    }

    pub const fn usb2(self) -> bool {
        bit(self.0, 4)
    }

    pub const fn usb3(self) -> bool {
        bit(self.0, 5)
    }

    /// USB 3 may run at Gen 2 speed.
    pub const fn usb3_gen2(self) -> bool {
        bit(self.0, 6)
    }

    pub const fn data_role(self) -> DataRole {
        if bit(self.0, 7) { DataRole::Ufp } else { DataRole::Dfp }
    }

    pub const fn display_port(self) -> bool {
        bit(self.0, 8)
    }

    /// This port is the DisplayPort sink, not the source.
    pub const fn display_port_sink(self) -> bool {
        bit(self.0, 9)
    }

    pub(crate) const fn pin_group(self) -> u32 {
        field(self.0, 10, 2)
    }

    pub const fn thunderbolt(self) -> bool {
        bit(self.0, 16)
    }

    pub const fn legacy_adapter(self) -> bool {
        bit(self.0, 17)
    }

    pub const fn optical_cable(self) -> bool {
        bit(self.0, 18)
    }

    /// `None` for a reserved value.
    pub const fn cable_speed(self) -> Option<CableSpeed> {
        match field(self.0, 25, 3) {
            1 => Some(CableSpeed::Usb3Gen1),
            2 => Some(CableSpeed::Gbps10),
            3 => Some(CableSpeed::Gbps10And20),
            _ => None,
        }
    }

    /// `None` for a reserved value.
    pub const fn cable_generation(self) -> Option<CableGeneration> {
        match field(self.0, 28, 2) {
            0 => Some(CableGeneration::Third),
            1 => Some(CableGeneration::Fourth),
            _ => None,
        }
    }

    pub(crate) const fn reserved(self) -> u32 {
        self.0 & Self::RESERVED
    }
}

/// Register 0x58. The message words are raw: their fields belong to the DisplayPort standard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DpStatus {
    flags: u8,
    pub status_tx: u32,
    pub status_rx: u32,
    pub configure: u32,
    pub mode_data: u32,
}

impl DpStatus {
    pub fn from_bytes(bytes: [u8; 17]) -> Self {
        let word = |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
        Self {
            flags: bytes[0],
            status_tx: word(1),
            status_rx: word(5),
            configure: word(9),
            mode_data: word(13),
        }
    }

    pub const fn partner_detected(self) -> bool {
        bit(self.flags as u32, 0)
    }

    pub const fn mode_active(self) -> bool {
        bit(self.flags as u32, 1)
    }
}

/// The first byte of register 0x59.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThunderboltStatus(pub u8);

impl ThunderboltStatus {
    pub const fn partner_detected(self) -> bool {
        bit(self.0 as u32, 0)
    }

    pub const fn mode_active(self) -> bool {
        bit(self.0 as u32, 1)
    }

    /// Zero without an error. The manual does not explain the other values.
    pub const fn error_code(self) -> u8 {
        field(self.0 as u32, 2, 3) as u8
    }
}

/// One consistent set of status registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortRegisters {
    pub status: Status,
    pub power: PowerStatus,
    pub display_port: DpStatus,
    pub thunderbolt: ThunderboltStatus,
    pub data: DataStatus,
}
