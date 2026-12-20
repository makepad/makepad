//! HCI transports: how whole HCI packets reach the controller, independent of the bus.
//!
//! [`HciTransport`] is the seam [`super::BtController`] drives: commands and ACL out, whole
//! event and ACL packets in, never an H4 type byte. Two buses implement it here:
//!
//! - [`UsbHciTransport`]: USB Bluetooth (class E0:01:01): commands on endpoint 0 as class
//!   requests, events on the interrupt endpoint, ACL on the bulk pair, each joined into whole
//!   packets ([`PacketAssembler`]).
//! - [`UartH4Transport`]: a byte stream with H4 framing (Core spec Vol 4 Part A): a type byte
//!   (`0x01` command, `0x02` ACL, `0x04` event), then the packet. A bounded state machine
//!   ([`H4Parser`]) splits the stream; a byte that cannot start a packet, or a header naming
//!   more than [`MAX_HCI_PACKET`] bytes, is dropped and the parser looks for the next type byte.
//!
//! Cost per poll: at most [`POLL_READS`] reads of the bus, one pass over each byte.
#![forbid(unsafe_code)]

use super::hci::{le16, PacketAssembler, StreamKind};
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use makepad_os_core::drv::{UsbDeviceCap, UsbError};
use makepad_os_core::usb::{walk_config, ConfigItem, SetupPacket};

pub const USB_CLASS_WIRELESS: u8 = 0xE0;
pub const USB_SUBCLASS_RF: u8 = 0x01;
pub const USB_PROTOCOL_BLUETOOTH: u8 = 0x01;

/// Reads of the bus per `poll_events` / `poll_acl` call.
pub const POLL_READS: usize = 64;
/// The longest HCI packet a transport carries: a 1024-byte ACL payload and its header.
pub const MAX_HCI_PACKET: usize = 1028;
const USB_TIMEOUT_MS: u32 = 200;

/// Unified transport failure independent of bus (USB, PCIe, UART).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportError {
    Usb(UsbError),
    Disconnected,
    Timeout,
    QueueFull,
    BadFrame,
    HardwareFault(u32),
    FirmwareMissing(&'static str),
    CalibrationMissing(&'static str),
    NotReady,
}

impl From<UsbError> for TransportError {
    fn from(e: UsbError) -> Self {
        TransportError::Usb(e)
    }
}

/// Complete HCI packet boundary abstraction.
///
/// Implementations MUST deliver whole HCI Event packets (`[evt_code, plen, params..]`) and whole
/// HCI ACL packets (`[handle_flags_lo, handle_flags_hi, len_lo, len_hi, payload..]`) without any
/// H4 type-indicator prefix byte.
pub trait HciTransport {
    /// Sends one complete HCI command packet `[opcode_lo, opcode_hi, plen, params..]`.
    fn send_cmd(&mut self, pkt: &[u8]) -> Result<(), TransportError>;

    /// Sends one complete HCI ACL packet `[hdr_lo, hdr_hi, len_lo, len_hi, payload..]`.
    /// Returns `Ok(false)` when the transport TX ring/pipe is temporarily busy (retry next poll).
    fn send_acl(&mut self, pkt: &[u8]) -> Result<bool, TransportError>;

    /// Drains up to `max_packets` completed HCI Event packets from the controller.
    /// `timeout_ms == 0` is strictly non-blocking (used inside `BtController::poll`).
    /// Returns the number of complete event packets handed to `on_event`.
    fn poll_events(&mut self, timeout_ms: u32, max_packets: usize, on_event: &mut dyn FnMut(&[u8])) -> Result<usize, TransportError>;

    /// Drains up to `max_packets` completed HCI ACL packets from the controller.
    fn poll_acl(&mut self, timeout_ms: u32, max_packets: usize, on_acl: &mut dyn FnMut(&[u8])) -> Result<usize, TransportError>;

    /// Optional transport-specific BD_ADDR override (e.g. from Apple ADT `bluetooth-mac-address`).
    fn preferred_bd_addr(&self) -> Option<[u8; 6]> {
        None
    }

    /// True if the transport supports Bluetooth Low Energy HCI commands.
    fn supports_le(&self) -> bool {
        true
    }

    /// True if `BtController::init` should issue `HCI_RESET` before reading controller state.
    /// Transports that already ran `HCI_RESET` + calibration + `BD_ADDR` during boot can return
    /// `false` so a second reset does not discard volatile chip state.
    fn needs_hci_reset(&self) -> bool {
        true
    }
}

/// Hands queued packets out, at most `max` minus what was already handed out.
fn drain(q: &mut VecDeque<Vec<u8>>, done: &mut usize, max: usize, out: &mut dyn FnMut(&[u8])) {
    while *done < max {
        let Some(p) = q.pop_front() else { return };
        out(&p);
        *done += 1;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BtEndpoints {
    pub event_in: u8,
    pub acl_in: u8,
    pub acl_out: u8,
    pub event_mps: u16,
    pub acl_mps: u16,
}

/// The Bluetooth interface of a configuration and its three endpoints (alternate setting 0).
pub fn find_endpoints(config: &[u8]) -> Option<(u8, BtEndpoints)> {
    let (mut iface, mut open) = (None, false);
    let (mut event, mut acl_in, mut acl_out) = (None, None, None);
    walk_config(config, |item| match item {
        ConfigItem::Interface(i) => {
            open = iface.is_none() && i.alt == 0 && (i.class, i.subclass, i.protocol) == (USB_CLASS_WIRELESS, USB_SUBCLASS_RF, USB_PROTOCOL_BLUETOOTH);
            if open {
                iface = Some(i.number);
            }
        }
        ConfigItem::Endpoint(e) if open => match (e.address & 0x80 != 0, e.attributes & 3) {
            (true, 3) => event = event.or(Some(e)),
            (true, 2) => acl_in = acl_in.or(Some(e)),
            (false, 2) => acl_out = acl_out.or(Some(e)),
            _ => {}
        },
        _ => {}
    });
    let (event, acl_in, acl_out) = (event?, acl_in?, acl_out?);
    Some((iface?, BtEndpoints { event_in: event.address, acl_in: acl_in.address, acl_out: acl_out.address, event_mps: event.max_packet, acl_mps: acl_in.max_packet.min(acl_out.max_packet) }))
}

/// USB Bluetooth over `makepad_os_core::drv::UsbDeviceCap`. A USB timeout of 0 may mean "no
/// limit" to a host controller, so a non-blocking poll reads with 1 ms.
pub struct UsbHciTransport<U: UsbDeviceCap> {
    usb: U,
    eps: BtEndpoints,
    evt_in: PacketAssembler,
    acl_in: PacketAssembler,
    events: VecDeque<Vec<u8>>,
    acl: VecDeque<Vec<u8>>,
}

impl<U: UsbDeviceCap> UsbHciTransport<U> {
    /// The device's Bluetooth interface and endpoints; `None` without one.
    pub fn probe(usb: U) -> Option<Self> {
        let (_, eps) = find_endpoints(usb.config_desc())?;
        Some(Self { usb, eps, evt_in: PacketAssembler::new(StreamKind::Event), acl_in: PacketAssembler::new(StreamKind::Acl), events: VecDeque::new(), acl: VecDeque::new() })
    }

    pub fn endpoints(&self) -> BtEndpoints {
        self.eps
    }

    pub fn usb(&self) -> &U {
        &self.usb
    }

    /// One transfer from `ep` into its assembler; `false` when there was none.
    fn read(&mut self, event: bool, buf: &mut [u8], timeout_ms: u32) -> Result<bool, TransportError> {
        let timeout_ms = timeout_ms.max(1);
        let (ep, got) = if event {
            (self.eps.event_in, self.usb.interrupt_in(self.eps.event_in, buf, timeout_ms))
        } else {
            (self.eps.acl_in, self.usb.bulk_in(self.eps.acl_in, buf, timeout_ms))
        };
        match got {
            Ok(0) | Err(UsbError::Timeout) => Ok(false),
            Ok(n) => {
                let (asm, q) = if event { (&mut self.evt_in, &mut self.events) } else { (&mut self.acl_in, &mut self.acl) };
                asm.push(&buf[..n], &mut |p| q.push_back(p.to_vec()));
                Ok(true)
            }
            Err(UsbError::Stall) => {
                self.usb.reset_endpoint(ep)?;
                Ok(false)
            }
            Err(e) => Err(e.into()),
        }
    }

    fn poll(&mut self, event: bool, timeout_ms: u32, max: usize, out: &mut dyn FnMut(&[u8])) -> Result<usize, TransportError> {
        let mut done = 0;
        let mut buf = alloc::vec![0u8; if event { 260 } else { usize::from(self.eps.acl_mps.max(64)) * 16 }];
        for _ in 0..POLL_READS {
            drain(if event { &mut self.events } else { &mut self.acl }, &mut done, max, out);
            if done >= max || !self.read(event, &mut buf, timeout_ms)? {
                break;
            }
        }
        drain(if event { &mut self.events } else { &mut self.acl }, &mut done, max, out);
        Ok(done)
    }
}

impl<U: UsbDeviceCap> HciTransport for UsbHciTransport<U> {
    fn send_cmd(&mut self, pkt: &[u8]) -> Result<(), TransportError> {
        let mut pkt = pkt.to_vec();
        let setup = SetupPacket::new(0x20, 0, 0, 0, pkt.len() as u16);
        self.usb.control_transfer(setup, &mut pkt, USB_TIMEOUT_MS)?;
        Ok(())
    }

    fn send_acl(&mut self, pkt: &[u8]) -> Result<bool, TransportError> {
        match self.usb.bulk_out(self.eps.acl_out, pkt, USB_TIMEOUT_MS) {
            Ok(_) => Ok(true),
            Err(UsbError::Timeout) => Ok(false),
            Err(UsbError::Stall) => {
                self.usb.reset_endpoint(self.eps.acl_out)?;
                Ok(false)
            }
            Err(e) => Err(e.into()),
        }
    }

    fn poll_events(&mut self, timeout_ms: u32, max_packets: usize, on_event: &mut dyn FnMut(&[u8])) -> Result<usize, TransportError> {
        self.poll(true, timeout_ms, max_packets, on_event)
    }

    fn poll_acl(&mut self, timeout_ms: u32, max_packets: usize, on_acl: &mut dyn FnMut(&[u8])) -> Result<usize, TransportError> {
        self.poll(false, timeout_ms, max_packets, on_acl)
    }
}

/// A serial line to the controller (a UART, or a bus that hands over the raw H4 stream).
pub trait H4ByteStream {
    /// Writes every byte of `bytes`.
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), TransportError>;
    /// Reads what has arrived into `buf`, waiting at most `timeout_ms` (0: not at all);
    /// `Ok(0)` when nothing came.
    fn read(&mut self, buf: &mut [u8], timeout_ms: u32) -> Result<usize, TransportError>;
}

pub const H4_CMD: u8 = 0x01;
pub const H4_ACL: u8 = 0x02;
pub const H4_EVT: u8 = 0x04;

/// Splits an H4 byte stream into packets: one pass, one fixed buffer, no allocation.
pub struct H4Parser {
    /// The packet type being read, or 0 while looking for a type byte.
    kind: u8,
    buf: [u8; MAX_HCI_PACKET],
    len: usize,
    /// Bytes skipped to find the next packet start.
    pub dropped: u32,
}

impl Default for H4Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl H4Parser {
    pub const fn new() -> Self {
        Self { kind: 0, buf: [0; MAX_HCI_PACKET], len: 0, dropped: 0 }
    }

    /// The whole packet's length once its header is in.
    fn packet_len(&self) -> Option<usize> {
        match self.kind {
            H4_EVT if self.len >= 2 => Some(2 + usize::from(self.buf[1])),
            H4_ACL if self.len >= 4 => Some(4 + usize::from(le16(&self.buf, 2))),
            _ => None,
        }
    }

    /// Feeds bytes; every packet they complete goes to `out` as `(type, packet)`.
    pub fn push(&mut self, bytes: &[u8], out: &mut impl FnMut(u8, &[u8])) {
        for &b in bytes {
            if self.kind == 0 {
                if b == H4_EVT || b == H4_ACL {
                    (self.kind, self.len) = (b, 0);
                } else {
                    self.dropped += 1;
                }
                continue;
            }
            self.buf[self.len] = b;
            self.len += 1;
            match self.packet_len() {
                Some(n) if n > MAX_HCI_PACKET => {
                    // A header no controller sends: line noise. Look for the next type byte.
                    self.dropped += 1 + self.len as u32;
                    self.kind = 0;
                }
                Some(n) if n == self.len => {
                    out(self.kind, &self.buf[..n]);
                    self.kind = 0;
                }
                _ => {}
            }
        }
    }
}

/// HCI over an H4 byte stream.
pub struct UartH4Transport<S: H4ByteStream> {
    stream: S,
    parser: H4Parser,
    events: VecDeque<Vec<u8>>,
    acl: VecDeque<Vec<u8>>,
}

impl<S: H4ByteStream> UartH4Transport<S> {
    pub fn new(stream: S) -> Self {
        Self { stream, parser: H4Parser::new(), events: VecDeque::new(), acl: VecDeque::new() }
    }

    pub fn stream(&self) -> &S {
        &self.stream
    }

    /// Stream bytes skipped while resynchronising.
    pub fn dropped(&self) -> u32 {
        self.parser.dropped
    }

    fn send(&mut self, kind: u8, pkt: &[u8]) -> Result<(), TransportError> {
        let mut framed = Vec::with_capacity(1 + pkt.len());
        framed.push(kind);
        framed.extend_from_slice(pkt);
        self.stream.write_all(&framed)
    }

    fn poll(&mut self, event: bool, timeout_ms: u32, max: usize, out: &mut dyn FnMut(&[u8])) -> Result<usize, TransportError> {
        let mut done = 0;
        let mut buf = [0u8; 256];
        for _ in 0..POLL_READS {
            drain(if event { &mut self.events } else { &mut self.acl }, &mut done, max, out);
            if done >= max {
                break;
            }
            let n = self.stream.read(&mut buf, timeout_ms)?;
            if n == 0 {
                break;
            }
            let (events, acl) = (&mut self.events, &mut self.acl);
            self.parser.push(&buf[..n.min(buf.len())], &mut |kind, p| if kind == H4_EVT { events.push_back(p.to_vec()) } else { acl.push_back(p.to_vec()) });
        }
        drain(if event { &mut self.events } else { &mut self.acl }, &mut done, max, out);
        Ok(done)
    }
}

impl<S: H4ByteStream> HciTransport for UartH4Transport<S> {
    fn send_cmd(&mut self, pkt: &[u8]) -> Result<(), TransportError> {
        self.send(H4_CMD, pkt)
    }

    fn send_acl(&mut self, pkt: &[u8]) -> Result<bool, TransportError> {
        self.send(H4_ACL, pkt).map(|()| true)
    }

    fn poll_events(&mut self, timeout_ms: u32, max_packets: usize, on_event: &mut dyn FnMut(&[u8])) -> Result<usize, TransportError> {
        self.poll(true, timeout_ms, max_packets, on_event)
    }

    fn poll_acl(&mut self, timeout_ms: u32, max_packets: usize, on_acl: &mut dyn FnMut(&[u8])) -> Result<usize, TransportError> {
        self.poll(false, timeout_ms, max_packets, on_acl)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;

    /// A line that hands over one byte per read and records what was written.
    struct Line {
        rx: VecDeque<u8>,
        tx: Vec<u8>,
    }

    impl H4ByteStream for Line {
        fn write_all(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
            self.tx.extend_from_slice(bytes);
            Ok(())
        }
        fn read(&mut self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize, TransportError> {
            match self.rx.pop_front() {
                Some(b) => {
                    buf[0] = b;
                    Ok(1)
                }
                None => Ok(0),
            }
        }
    }

    #[test]
    fn uart_h4_transport_reassembles_fragmented_events_acl_and_recovers_desync() {
        let event = [0x0E, 0x04, 0x01, 0x03, 0x0C, 0x00]; // Command Complete for HCI_Reset
        let acl = [0x41, 0x20, 0x05, 0x00, 0x01, 0x00, 0x04, 0x00, 0xAA];
        let mut big = vec![0u8; 4 + 1024];
        big[..4].copy_from_slice(&[0x42, 0x20, 0x00, 0x04]); // the largest ACL packet allowed
        let mut rx = Vec::new();
        rx.extend_from_slice(&[0xFF, 0x00]); // noise before the first packet
        rx.push(H4_EVT);
        rx.extend_from_slice(&event);
        rx.push(H4_ACL);
        rx.extend_from_slice(&acl);
        rx.extend_from_slice(&[H4_ACL, 0x41, 0x20, 0x01, 0x04]); // names 1025 payload bytes: noise
        rx.extend_from_slice(&[0x13]); // a stray byte after it
        rx.push(H4_ACL);
        rx.extend_from_slice(&big);
        rx.push(H4_EVT);
        rx.extend_from_slice(&event);
        let mut t = UartH4Transport::new(Line { rx: rx.into_iter().collect(), tx: Vec::new() });

        let (mut events, mut acls) = (Vec::new(), Vec::new());
        // One byte per read: a single poll of 64 reads cannot finish everything; later polls do.
        for _ in 0..64 {
            t.poll_events(0, 8, &mut |e| events.push(e.to_vec())).unwrap();
            t.poll_acl(0, 8, &mut |a| acls.push(a.to_vec())).unwrap();
        }
        assert_eq!(events, [event.to_vec(), event.to_vec()], "events split into single bytes come out whole");
        assert_eq!(acls, [acl.to_vec(), big], "ACL packets too, the largest included");
        assert_eq!(t.dropped(), 2 + 5 + 1, "noise, the impossible header and the stray byte are skipped");

        // `max_packets` bounds what one call hands out; the rest stays queued.
        let mut t = UartH4Transport::new(Line { rx: [[H4_EVT].as_slice(), &event, &[H4_EVT], &event].concat().into_iter().collect(), tx: Vec::new() });
        let mut n = 0;
        assert_eq!(t.poll_events(0, 1, &mut |_| n += 1).unwrap(), 1);
        assert_eq!(t.poll_events(0, 1, &mut |_| n += 1).unwrap(), 1);
        assert_eq!((n, t.poll_events(0, 1, &mut |_| n += 1).unwrap()), (2, 0));

        // Sends carry their H4 type byte.
        t.send_cmd(&[0x03, 0x0C, 0x00]).unwrap();
        assert!(t.send_acl(&acl).unwrap());
        assert_eq!(t.stream().tx, [[H4_CMD, 0x03, 0x0C, 0x00].as_slice(), &[H4_ACL], &acl].concat());
    }
}
