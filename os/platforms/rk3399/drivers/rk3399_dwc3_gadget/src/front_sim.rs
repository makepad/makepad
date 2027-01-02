//! A simulated hub on the front port, for a machine without the board: the system's Wi-Fi
//! adapter and disk, which stay protected, and a composite test device to forward.
use crate::{gadget::*, passthrough::*, port::*, usb2::*};
use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicU8, Ordering};
use makepad_os_core::safe_hw::UsbError;
use makepad_os_core::usb::{DESC_CONFIG, DESC_DEVICE, DESC_HID, DESC_HID_REPORT, DESC_STRING};

pub const SIM_WIFI: u32 = 1;
pub const SIM_DUT: u32 = 2;
pub const SIM_STORE: u32 = 3;
/// The test device's endpoints: a keyboard, a serial port and, at setting 1 of interface 3, a
/// vendor loopback.
pub const DUT_KEY_IN: u8 = 0x81;
pub const DUT_SERIAL_IN: u8 = 0x83;
pub const DUT_SERIAL_OUT: u8 = 0x03;
pub const DUT_LOOP_IN: u8 = 0x88;
pub const DUT_LOOP_OUT: u8 = 0x05;
/// A loopback packet of these bytes makes the endpoint stall until its halt is cleared.
pub const DUT_STALL: &[u8] = b"stall";

const DEVICE: [u8; 18] = [18, 1, 0, 2, 0xef, 2, 1, 64, 0x09, 0x12, 0x01, 0x00, 0, 1, 1, 2, 3, 1];
const REPORT: &[u8] = &[
    0x05, 1, 0x09, 6, 0xa1, 1, 0x05, 7, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 8, 0x81, 2, 0x75, 8,
    0x95, 7, 0x81, 1, 0xc0,
];
#[rustfmt::skip]
const CONFIG: [u8; 127] = [
    9, 2, 127, 0, 4, 1, 0, 0x80, 50,
    9, 4, 0, 0, 1, 3, 1, 1, 0,
    9, 0x21, 0x11, 1, 0, 1, 0x22, REPORT.len() as u8, 0,
    7, 5, DUT_KEY_IN, 3, 8, 0, 4,
    8, 11, 1, 2, 2, 2, 0, 0,
    9, 4, 1, 0, 1, 2, 2, 0, 0,
    5, 0x24, 0, 0x20, 1, 4, 0x24, 2, 6, 5, 0x24, 6, 1, 2,
    7, 5, 0x82, 3, 16, 0, 7,
    9, 4, 2, 0, 2, 10, 0, 0, 0,
    7, 5, DUT_SERIAL_IN, 2, 0, 2, 0,
    7, 5, DUT_SERIAL_OUT, 2, 0, 2, 0,
    9, 4, 3, 0, 0, 0xff, 0, 0, 0,
    9, 4, 3, 1, 2, 0xff, 0, 0, 0,
    7, 5, DUT_LOOP_IN, 2, 0, 2, 0,
    7, 5, DUT_LOOP_OUT, 2, 0, 2, 0,
];

struct Hub {
    /// Bit `dev_id` while it is plugged in.
    present: AtomicU8,
    claimed: AtomicU8,
    protected: [AtomicU8; 4],
}
#[derive(Clone)]
pub struct SimFrontHub(Arc<Hub>);
impl Default for SimFrontHub {
    fn default() -> Self {
        let reason = |r: Protection| AtomicU8::new(r as u8);
        Self(Arc::new(Hub {
            present: AtomicU8::new(1 << SIM_WIFI | 1 << SIM_DUT | 1 << SIM_STORE),
            claimed: AtomicU8::new(0),
            protected: [Protection::None, Protection::Wifi, Protection::None, Protection::OsStore].map(reason),
        }))
    }
}
impl SimFrontHub {
    fn has(&self, dev_id: u32) -> bool {
        dev_id < 8 && self.0.present.load(Ordering::Acquire) & 1 << dev_id != 0
    }
    /// Pull the device out of the hub, or put it back.
    pub fn plug(&self, dev_id: u32, present: bool) {
        let bit = 1u8.checked_shl(dev_id).unwrap_or(0);
        if present {
            self.0.present.fetch_or(bit, Ordering::AcqRel);
        } else {
            self.0.present.fetch_and(!bit, Ordering::AcqRel);
        }
    }
}
impl FrontHub for SimFrontHub {
    fn list(&self) -> Vec<FrontDeviceInfo> {
        let device = |dev_id: u32, (vendor, product), class: [u8; 3], bound, text: &str| {
            let mut name = [0; 48];
            name[..text.len()].copy_from_slice(text.as_bytes());
            let claimed = self.0.claimed.load(Ordering::Acquire) & 1 << dev_id != 0;
            FrontDeviceInfo {
                dev_id,
                vendor,
                product,
                class: class[0],
                subclass: class[1],
                protocol: class[2],
                speed: 3,
                root_port: 1,
                depth: 1,
                route: dev_id,
                bound: if claimed { makepad_os_core::abi::USB_BOUND_PASSTHROUGH } else { bound },
                protected: Protection::from_wire(self.0.protected[dev_id as usize].load(Ordering::Acquire))
                    .unwrap_or_default(),
                name,
            }
        };
        use makepad_os_core::abi::{USB_BOUND_HID, USB_BOUND_MSC, USB_BOUND_SERIAL};
        [
            device(SIM_WIFI, (0x2357, 0x012d), [0xff; 3], 0, "Archer T3U Wi-Fi"),
            device(SIM_DUT, (0x1209, 0x0001), [0xef, 2, 1], USB_BOUND_HID | USB_BOUND_SERIAL, "Composite test device"),
            device(SIM_STORE, (0x0781, 0x5581), [8, 6, 0x50], USB_BOUND_MSC, "USB disk"),
        ]
        .into_iter()
        .filter(|d| self.has(d.dev_id))
        .collect()
    }
    fn protect(&self, dev_id: u32, reason: Protection) -> i64 {
        if !self.has(dev_id) {
            return ENODEV;
        }
        self.0.protected[dev_id as usize].store(reason as u8, Ordering::Release);
        0
    }
    fn claim(&self, dev_id: u32) -> Result<Box<dyn FrontUsbHost>> {
        if !self.has(dev_id) {
            return Err(Error::Disconnected);
        }
        if dev_id != SIM_DUT || self.0.protected[dev_id as usize].load(Ordering::Acquire) != 0 {
            return Err(Error::Busy);
        }
        self.0.claimed.fetch_or(1 << dev_id, Ordering::AcqRel);
        let mut dut = Dut::default();
        dut.hub = self.clone();
        Ok(Box::new(dut))
    }
}

#[derive(Default)]
struct Dut {
    hub: SimFrontHub,
    configured: bool,
    loopback: bool,
    serial: VecDeque<Vec<u8>>,
    looped: VecDeque<Vec<u8>>,
    halted: Vec<u8>,
    scratch: Vec<u8>,
    coding: Vec<u8>,
    polls: u32,
}
impl Drop for Dut {
    fn drop(&mut self) {
        self.hub.0.claimed.fetch_and(!(1 << SIM_DUT), Ordering::AcqRel);
    }
}
impl Dut {
    fn open(&self, address: u8) -> core::result::Result<(), UsbError> {
        if !self.is_connected() {
            return Err(UsbError::Disconnected);
        }
        let looped = matches!(address, DUT_LOOP_IN | DUT_LOOP_OUT);
        if !self.configured || looped && !self.loopback {
            return Err(UsbError::InvalidArg);
        }
        if self.halted.contains(&address) { Err(UsbError::Stall) } else { Ok(()) }
    }
}
fn text(s: &str) -> Vec<u8> {
    let mut b = vec![0, DESC_STRING];
    b.extend(s.encode_utf16().flat_map(u16::to_le_bytes));
    b[0] = b.len() as u8;
    b
}
impl FrontUsbHost for Dut {
    fn speed(&self) -> Speed {
        Speed::High
    }
    fn is_connected(&self) -> bool {
        self.hub.has(SIM_DUT)
    }
    fn control_transfer(&mut self, s: SetupPacket, data: &mut [u8]) -> core::result::Result<usize, UsbError> {
        if !self.is_connected() {
            return Err(UsbError::Disconnected);
        }
        let (kind, index) = ((s.value >> 8) as u8, s.value as u8);
        let answer = match (s.request_type, s.request) {
            (0x80, GET_DESCRIPTOR) => match (kind, index) {
                (DESC_DEVICE, 0) => DEVICE.to_vec(),
                (DESC_CONFIG, 0) => CONFIG.to_vec(),
                (DESC_STRING, 0) => vec![4, DESC_STRING, 9, 4],
                (DESC_STRING, 1) => text("Makepad"),
                (DESC_STRING, 2) => text("Composite test device"),
                (DESC_STRING, 3) => text("SIM-0001"),
                _ => return Err(UsbError::Stall),
            },
            (0x81, GET_DESCRIPTOR) if kind == DESC_HID_REPORT => REPORT.to_vec(),
            (0x81, GET_DESCRIPTOR) if kind == DESC_HID => CONFIG[18..27].to_vec(),
            (0x80, GET_CONFIGURATION) => vec![u8::from(self.configured)],
            (0x82, GET_STATUS) => vec![u8::from(self.halted.contains(&(s.index as u8))), 0],
            (0x80 | 0x81, GET_STATUS) => vec![0, 0],
            (0x81, GET_INTERFACE) => vec![u8::from(self.loopback && s.index == 3)],
            (0xa1, GET_LINE_CODING) => self.coding.clone(),
            (0xc0, 1) => self.scratch.clone(),
            (0x40, 1) => {
                self.scratch = data.to_vec();
                return Ok(data.len());
            }
            (0x21, SET_LINE_CODING) if s.index == 1 => {
                self.coding = data.to_vec();
                return Ok(data.len());
            }
            (0, SET_CONFIGURATION) if s.value < 2 => {
                (self.configured, self.loopback) = (s.value == 1, false);
                self.halted.clear();
                return Ok(0);
            }
            (2, SET_FEATURE) => {
                self.halted.push(s.index as u8);
                return Ok(0);
            }
            (0x21, SET_IDLE | SET_PROTOCOL | SET_REPORT | SET_CONTROL_LINE_STATE) => return Ok(data.len()),
            _ => return Err(UsbError::Stall),
        };
        let n = answer.len().min(data.len());
        data[..n].copy_from_slice(&answer[..n]);
        Ok(n)
    }
    fn configure_endpoints(&mut self, _: &[u8]) -> core::result::Result<(), UsbError> {
        self.serial.clear();
        self.looped.clear();
        Ok(())
    }
    fn set_interface(&mut self, interface: u8, setting: u8) -> core::result::Result<(), UsbError> {
        match (interface, setting) {
            (3, 0 | 1) => self.loopback = setting == 1,
            (0..=2, 0) => {}
            _ => return Err(UsbError::Stall),
        }
        Ok(())
    }
    fn reset_endpoint(&mut self, address: u8) -> core::result::Result<(), UsbError> {
        self.halted.retain(|&ep| ep != address);
        Ok(())
    }
    fn poll_in(&mut self, address: u8, buf: &mut [u8]) -> core::result::Result<Option<usize>, UsbError> {
        self.open(address)?;
        let packet = match address {
            DUT_KEY_IN => {
                // One key, pressed and let go now and then.
                self.polls = self.polls.wrapping_add(1);
                (self.polls % 64 == 0).then(|| vec![0, 0, if self.polls % 128 == 0 { 0 } else { 4 }, 0, 0, 0, 0, 0])
            }
            DUT_SERIAL_IN => self.serial.pop_front(),
            DUT_LOOP_IN => self.looped.pop_front(),
            _ => None,
        };
        Ok(packet.map(|p| {
            buf[..p.len()].copy_from_slice(&p);
            p.len()
        }))
    }
    fn poll_out(&mut self, address: u8, data: &[u8]) -> core::result::Result<Option<usize>, UsbError> {
        self.open(address)?;
        match address {
            DUT_LOOP_OUT if data == DUT_STALL => {
                self.halted.push(address);
                return Err(UsbError::Stall);
            }
            DUT_LOOP_OUT => self.looped.push_back(data.to_vec()),
            _ => self.serial.push_back(data.to_vec()),
        }
        Ok(Some(data.len()))
    }
}
