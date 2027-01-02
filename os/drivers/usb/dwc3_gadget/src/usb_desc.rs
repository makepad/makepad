//! What the device tells a host about itself: USB 2.0 chapter 9, the interface association ECN,
//! CDC 1.2 and its ECM and PSTN subclasses. macOS and Linux have drivers for both functions.
use crate::cdc_ecm::{MacPair, MAX_FRAME};
use makepad_os_core::usb::{DESC_CONFIG, DESC_DEVICE, DESC_STRING};

pub const DESC_QUALIFIER: u8 = 6;
pub const DESC_OTHER_SPEED: u8 = 7;

pub const ECM_CONTROL: u8 = 0;
/// Setting 0 has no endpoints; setting 1 is the running link.
pub const ECM_DATA: u8 = 1;
pub const ACM_CONTROL: u8 = 2;
pub const ACM_DATA: u8 = 3;
pub const INTERFACES: u8 = 4;

pub const NOTIFY_PACKET: u16 = 16;
/// 32 ms in microframes, as a power of two, and in full-speed frames.
const NOTIFY_INTERVAL: [u8; 2] = [9, 32];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speed {
    Full,
    High,
}
impl Speed {
    pub const fn bulk_packet(self) -> u16 {
        match self {
            Self::Full => 64,
            Self::High => 512,
        }
    }
    pub const fn bits_per_second(self) -> u32 {
        match self {
            Self::Full => 12_000_000,
            Self::High => 480_000_000,
        }
    }
}

/// The endpoints beside the control one. The numbers index the controller's rings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Pipe {
    EcmNotify,
    EcmIn,
    EcmOut,
    AcmNotify,
    AcmIn,
    AcmOut,
}
impl Pipe {
    pub const COUNT: usize = 6;
    pub const ALL: [Self; Self::COUNT] =
        [Self::EcmNotify, Self::EcmIn, Self::EcmOut, Self::AcmNotify, Self::AcmIn, Self::AcmOut];
    pub const fn address(self) -> u8 {
        match self {
            Self::EcmNotify => 0x81,
            Self::EcmIn => 0x82,
            Self::EcmOut => 0x01,
            Self::AcmNotify => 0x83,
            Self::AcmIn => 0x84,
            Self::AcmOut => 0x02,
        }
    }
    pub fn from_address(address: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|pipe| pipe.address() == address)
    }
    pub const fn interface(self) -> u8 {
        match self {
            Self::EcmNotify => ECM_CONTROL,
            Self::EcmIn | Self::EcmOut => ECM_DATA,
            Self::AcmNotify => ACM_CONTROL,
            Self::AcmIn | Self::AcmOut => ACM_DATA,
        }
    }
    pub const fn is_in(self) -> bool {
        self.address() & 0x80 != 0
    }
    pub const fn is_notify(self) -> bool {
        matches!(self, Self::EcmNotify | Self::AcmNotify)
    }
    pub const fn packet(self, speed: Speed) -> u16 {
        if self.is_notify() { NOTIFY_PACKET } else { speed.bulk_packet() }
    }
    pub const fn bit(self) -> u8 {
        1 << self as u8
    }
}

/// What tells one device from another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    pub vendor: u16,
    pub product: u16,
    pub macs: MacPair,
}
impl Identity {
    /// Identifiers from the pid.codes range for private testing. A product needs its own.
    pub const fn development(unit: u64) -> Self {
        Self { vendor: 0x1209, product: 0x0009, macs: MacPair::from_unit(unit) }
    }
}

const STRING_MAKER: u8 = 1;
const STRING_PRODUCT: u8 = 2;
const STRING_SERIAL: u8 = 3;
const STRING_HOST_MAC: u8 = 4;
const ENGLISH_US: u16 = 0x0409;

pub const CONFIG_BYTES: usize = 154;

/// The class triple says that associations group the interfaces. USB 2.0, not 2.01: a host then
/// asks for no BOS descriptor and never uses LPM.
fn device(id: &Identity) -> [u8; 18] {
    let ([v0, v1], [p0, p1]) = (id.vendor.to_le_bytes(), id.product.to_le_bytes());
    [
        18, DESC_DEVICE, 0x00, 0x02, 0xef, 2, 1, 64, v0, v1, p0, p1, 0x00, 0x01,
        STRING_MAKER, STRING_PRODUCT, STRING_SERIAL, 1,
    ]
}
const QUALIFIER: [u8; 10] = [10, DESC_QUALIFIER, 0x00, 0x02, 0xef, 2, 1, 64, 1, 0];

/// `kind` is a configuration's or an other-speed configuration's.
pub const fn configuration(kind: u8, speed: Speed) -> [u8; CONFIG_BYTES] {
    let [t0, t1] = (CONFIG_BYTES as u16).to_le_bytes();
    let [b0, b1] = speed.bulk_packet().to_le_bytes();
    let [n0, n1] = NOTIFY_PACKET.to_le_bytes();
    let [s0, s1] = (MAX_FRAME as u16).to_le_bytes();
    let every = match speed {
        Speed::High => NOTIFY_INTERVAL[0],
        Speed::Full => NOTIFY_INTERVAL[1],
    };
    [
        // Self-powered, and up to 500 mA from the port.
        9, kind, t0, t1, INTERFACES, 1, 0, 0xc0, 250,
        // Ethernet: association, control interface, its functional descriptors, notifications.
        8, 11, ECM_CONTROL, 2, 2, 6, 0, 0,
        9, 4, ECM_CONTROL, 0, 1, 2, 6, 0, 0,
        5, 0x24, 0x00, 0x20, 0x01, // CDC 1.2
        5, 0x24, 0x06, ECM_CONTROL, ECM_DATA,
        13, 0x24, 0x0f, STRING_HOST_MAC, 0, 0, 0, 0, s0, s1, 0, 0, 0,
        7, 5, Pipe::EcmNotify.address(), 3, n0, n1, every,
        // The data interface: idle, then running.
        9, 4, ECM_DATA, 0, 0, 10, 0, 0, 0,
        9, 4, ECM_DATA, 1, 2, 10, 0, 0, 0,
        7, 5, Pipe::EcmIn.address(), 2, b0, b1, 0,
        7, 5, Pipe::EcmOut.address(), 2, b0, b1, 0,
        // Serial port: association, control interface, its functional descriptors, notifications.
        8, 11, ACM_CONTROL, 2, 2, 2, 0, 0,
        9, 4, ACM_CONTROL, 0, 1, 2, 2, 0, 0,
        5, 0x24, 0x00, 0x20, 0x01,
        5, 0x24, 0x01, 0, ACM_DATA, // no call management
        4, 0x24, 0x02, 2, // line coding and control lines
        5, 0x24, 0x06, ACM_CONTROL, ACM_DATA,
        7, 5, Pipe::AcmNotify.address(), 3, n0, n1, every,
        9, 4, ACM_DATA, 0, 2, 10, 0, 0, 0,
        7, 5, Pipe::AcmIn.address(), 2, b0, b1, 0,
        7, 5, Pipe::AcmOut.address(), 2, b0, b1, 0,
    ]
}

/// A string descriptor under construction.
struct Text<'a> {
    out: &'a mut [u8],
    len: usize,
}
impl Text<'_> {
    fn unit(&mut self, unit: u8) {
        if let Some(space) = self.out.get_mut(self.len..self.len + 2) {
            space.copy_from_slice(&[unit, 0]);
            self.len += 2;
        }
    }
    fn hex(&mut self, bytes: &[u8]) {
        for byte in bytes {
            for digit in [byte >> 4, byte & 15] {
                self.unit(b"0123456789ABCDEF"[usize::from(digit)])
            }
        }
    }
}

fn string(id: &Identity, index: u8, language: u16, out: &mut [u8; Descriptors::MAX]) -> Option<usize> {
    if index == 0 {
        let [l0, l1] = ENGLISH_US.to_le_bytes();
        out[..4].copy_from_slice(&[4, DESC_STRING, l0, l1]);
        return Some(4);
    }
    if language != ENGLISH_US {
        return None;
    }
    let mut text = Text { out, len: 2 };
    match index {
        STRING_MAKER => b"Makepad".iter().for_each(|&c| text.unit(c)),
        STRING_PRODUCT => b"MakepadOS USB Link".iter().for_each(|&c| text.unit(c)),
        STRING_SERIAL => text.hex(&id.macs.device),
        STRING_HOST_MAC => text.hex(&id.macs.host),
        _ => return None,
    }
    let len = text.len;
    out[..2].copy_from_slice(&[len as u8, DESC_STRING]);
    Some(len)
}

/// The answers to `GET_DESCRIPTOR`.
pub struct Descriptors;
impl Descriptors {
    /// The longest one.
    pub const MAX: usize = CONFIG_BYTES;
    /// Writes a descriptor to `out` and answers its length; `None` for one the device has not.
    pub fn get(id: &Identity, speed: Speed, value: u16, index: u16, out: &mut [u8; Self::MAX]) -> Option<usize> {
        let [number, kind] = value.to_le_bytes();
        let other = match speed {
            Speed::High => Speed::Full,
            Speed::Full => Speed::High,
        };
        match (kind, number) {
            // Only strings have an index: their language.
            (DESC_DEVICE | DESC_CONFIG | DESC_QUALIFIER | DESC_OTHER_SPEED, _) if index != 0 => None,
            (DESC_DEVICE, 0) => Some(put(out, &device(id))),
            (DESC_CONFIG, 0) => Some(put(out, &configuration(DESC_CONFIG, speed))),
            (DESC_QUALIFIER, 0) => Some(put(out, &QUALIFIER)),
            (DESC_OTHER_SPEED, 0) => Some(put(out, &configuration(DESC_OTHER_SPEED, other))),
            (DESC_STRING, _) => string(id, number, index, out),
            _ => None,
        }
    }
}
fn put(out: &mut [u8; Descriptors::MAX], bytes: &[u8]) -> usize {
    out[..bytes.len()].copy_from_slice(bytes);
    bytes.len()
}
