//! Ethernet framing and CDC link notifications shared by ECM and NCM.
use crate::{desc::Function, TIMEOUT_MS};
use makepad_os_core::safe_hw::{UsbDeviceCap, UsbError};
use makepad_os_core::usb::SetupPacket;

fn parse_mac(s: &[u8]) -> Option<[u8; 6]> {
    if s.len() != 12 {
        return None;
    }
    let mut mac = [0; 6];
    for (out, pair) in mac.iter_mut().zip(s.chunks_exact(2)) {
        let high = char::from(pair[0]).to_digit(16)?;
        let low = char::from(pair[1]).to_digit(16)?;
        *out = (high * 16 + low) as u8;
    }
    (mac[0] & 1 == 0 && mac != [0; 6]).then_some(mac)
}

pub(crate) fn mac_address(dev: &mut impl UsbDeviceCap, function: &Function) -> Result<[u8; 6], UsbError> {
    // One extra character distinguishes a long descriptor from a 12-digit MAC.
    let mut text = [0; 13];
    match dev.get_string_ascii(function.mac_index, &mut text) {
        Ok(n) => {
            if let Some(mac) = text.get(..n).and_then(parse_mac) {
                return Ok(mac);
            }
        }
        Err(UsbError::Disconnected) => return Err(UsbError::Disconnected),
        Err(_) => {}
    }
    let id = dev.device_desc();
    let [v0, v1] = id.vendor.to_be_bytes();
    let [p0, p1] = id.product.to_be_bytes();
    Ok([2, v0, v1, p0, p1, function.comm])
}

pub(crate) fn set_filter(dev: &mut impl UsbDeviceCap, comm: u8) -> Result<(), UsbError> {
    let setup = SetupPacket::class_interface_out(0x43, 0x000e, comm.into(), 0);
    match dev.control_transfer(setup, &mut [], TIMEOUT_MS)? {
        0 => Ok(()),
        _ => Err(UsbError::Io),
    }
}

pub(crate) fn write_transfer(
    dev: &mut impl UsbDeviceCap,
    f: &Function,
    bytes: &[u8],
    terminate: bool,
) -> Result<(), UsbError> {
    let ep = f.output.address;
    if dev.bulk_out(ep, bytes, TIMEOUT_MS)? != bytes.len() {
        return Err(UsbError::Io);
    }
    if terminate
        && bytes.len() % usize::from(f.output.max_packet_size()) == 0
        && dev.bulk_out(ep, &[], TIMEOUT_MS)? != 0
    {
        return Err(UsbError::Io);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notification {
    Connection(bool),
    Speed { downstream_bps: u32, upstream_bps: u32 },
}

pub(crate) fn notification(
    dev: &mut impl UsbDeviceCap,
    comm: u8,
    ep: u8,
    timeout: u32,
) -> Result<Notification, UsbError> {
    let mut bytes = [0; 16];
    let n = dev.interrupt_in(ep, &mut bytes, timeout)?;
    if !(8..=16).contains(&n) || bytes[0] != 0xa1 || bytes[4..6] != u16::from(comm).to_le_bytes() {
        return Err(UsbError::Io);
    }
    let value = u16::from_le_bytes([bytes[2], bytes[3]]);
    match (bytes[1], &bytes[6..8]) {
        (0, [0, 0]) if n == 8 && value <= 1 => Ok(Notification::Connection(value == 1)),
        (0x2a, [8, 0]) if value == 0 => {
            if n < 16 && dev.interrupt_in(ep, &mut bytes[n..], timeout)? != 16 - n {
                return Err(UsbError::Io);
            }
            Ok(Notification::Speed {
                downstream_bps: u32::from_le_bytes(core::array::from_fn(|i| bytes[8 + i])),
                upstream_bps: u32::from_le_bytes(core::array::from_fn(|i| bytes[12 + i])),
            })
        }
        _ => Err(UsbError::Io),
    }
}

/// A full input buffer (a packet multiple larger than any valid frame)
/// proves this frame is oversized. Drain its tail through the next short
/// packet, even when it arrives in a later receive call.
pub(crate) fn receive(
    buf: &[u8],
    n: usize,
    max_frame: usize,
    discarding: &mut bool,
    mut emit: impl FnMut(&[u8]),
) -> Result<usize, UsbError> {
    let bytes = buf.get(..n).ok_or(UsbError::Overflow)?;
    let skip = *discarding;
    *discarding = n == buf.len();
    if skip || !(14..=max_frame).contains(&n) {
        return Ok(0);
    }
    emit(bytes);
    Ok(1)
}
