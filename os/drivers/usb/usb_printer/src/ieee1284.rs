//! The printer class requests on endpoint 0: the IEEE 1284 device id, the
//! Centronics-style port status and the soft reset.

use alloc::{string::String, vec, vec::Vec};
use makepad_os_core::{
    safe_hw::{UsbDeviceCap, UsbError},
    usb::SetupPacket,
};

const GET_DEVICE_ID: u8 = 0;
const GET_PORT_STATUS: u8 = 1;
const SOFT_RESET: u8 = 2;
const CLASS_INTERFACE_IN: u8 = 0xa1;
const CLASS_INTERFACE_OUT: u8 = 0x21;
const TIMEOUT_MS: u32 = 1000;
const ID_BYTES: usize = 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceId {
    pub manufacturer: String,
    pub model: String,
    pub description: String,
    pub serial: String,
    /// The page languages the printer takes, e.g. `PDF`, `URF`, `PCL`.
    pub commands: Vec<String>,
}

impl DeviceId {
    /// Reads a `GET_DEVICE_ID` reply: a big-endian length that counts itself,
    /// then `KEY:value;` pairs. A length that does not fit the reply is
    /// ignored, and bytes that are not UTF-8 are replaced.
    pub fn parse(reply: &[u8]) -> DeviceId {
        let mut id = DeviceId::default();
        if reply.len() < 2 {
            return id;
        }
        let declared = usize::from(u16::from_be_bytes([reply[0], reply[1]]));
        let end = if (2..=reply.len()).contains(&declared) { declared } else { reply.len() };
        for field in String::from_utf8_lossy(&reply[2..end]).split(';') {
            let Some((key, value)) = field.split_once(':') else { continue };
            let value: String = value.chars().filter(|c| !c.is_control()).collect();
            let value = value.trim();
            let key = key.trim();
            let is = |names: &[&str]| names.iter().any(|n| key.eq_ignore_ascii_case(n));
            if is(&["MFG", "MANUFACTURER"]) {
                id.manufacturer = value.into();
            } else if is(&["MDL", "MODEL"]) {
                id.model = value.into();
            } else if is(&["DES", "DESCRIPTION"]) {
                id.description = value.into();
            } else if is(&["SN", "SERN", "SERIALNUMBER"]) {
                id.serial = value.into();
            } else if is(&["CMD", "COMMAND SET"]) {
                id.commands = value.split(',').map(str::trim).filter(|c| !c.is_empty()).map(String::from).collect();
            }
        }
        id
    }
}

/// What the port status byte says. It has no bit of its own for a paper jam:
/// a jam shows as the error bit without paper-empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortStatus {
    pub paper_empty: bool,
    pub selected: bool,
    pub error: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortFault {
    OutOfPaper,
    /// A jam, an open cover or another fault the port cannot name.
    Error,
    Offline,
}

impl PortStatus {
    pub fn from_byte(byte: u8) -> Self {
        Self { paper_empty: byte & 0x20 != 0, selected: byte & 0x10 != 0, error: byte & 0x08 == 0 }
    }

    pub fn fault(self) -> Option<PortFault> {
        if self.paper_empty {
            Some(PortFault::OutOfPaper)
        } else if self.error {
            Some(PortFault::Error)
        } else if !self.selected {
            Some(PortFault::Offline)
        } else {
            None
        }
    }
}

/// `GET_DEVICE_ID`: the interface is in the high byte of `wIndex`, its
/// alternate setting in the low one.
pub fn device_id(dev: &mut impl UsbDeviceCap, interface: u8, alt: u8) -> Result<DeviceId, UsbError> {
    let mut reply = vec![0; ID_BYTES];
    let index = u16::from_be_bytes([interface, alt]);
    let setup = SetupPacket::new(CLASS_INTERFACE_IN, GET_DEVICE_ID, 0, index, ID_BYTES as u16);
    let n = dev.control_transfer(setup, &mut reply, TIMEOUT_MS)?;
    Ok(DeviceId::parse(reply.get(..n).ok_or(UsbError::Overflow)?))
}

pub fn port_status(dev: &mut impl UsbDeviceCap, interface: u8) -> Result<PortStatus, UsbError> {
    let mut reply = [0];
    let setup = SetupPacket::new(CLASS_INTERFACE_IN, GET_PORT_STATUS, 0, interface.into(), 1);
    match dev.control_transfer(setup, &mut reply, TIMEOUT_MS)? {
        1 => Ok(PortStatus::from_byte(reply[0])),
        _ => Err(UsbError::Io),
    }
}

/// Flushes the printer's buffers and returns its bulk pipes to idle.
pub fn soft_reset(dev: &mut impl UsbDeviceCap, interface: u8) -> Result<(), UsbError> {
    let setup = SetupPacket::new(CLASS_INTERFACE_OUT, SOFT_RESET, 0, interface.into(), 0);
    dev.control_transfer(setup, &mut [], TIMEOUT_MS)?;
    Ok(())
}
