//! Bluetooth HCI packets (Core spec Vol 4 Part E), whatever the transport ([`super::transport`])
//! that carries them: commands, events and ACL data, for BR/EDR and LE.
//!
//! Everything here is a function of bytes: no length a controller sends is trusted beyond the
//! bytes that came with it, and a short or inconsistent packet parses as `None`.
#![forbid(unsafe_code)]

use alloc::vec::Vec;

pub const fn opcode(ogf: u16, ocf: u16) -> u16 {
    ogf << 10 | ocf
}

pub const HCI_INQUIRY: u16 = opcode(0x01, 0x0001);
pub const HCI_INQUIRY_CANCEL: u16 = opcode(0x01, 0x0002);
pub const HCI_CREATE_CONNECTION: u16 = opcode(0x01, 0x0005);
pub const HCI_DISCONNECT: u16 = opcode(0x01, 0x0006);
pub const HCI_ACCEPT_CONNECTION_REQUEST: u16 = opcode(0x01, 0x0009);
pub const HCI_REJECT_CONNECTION_REQUEST: u16 = opcode(0x01, 0x000A);
pub const HCI_LINK_KEY_REQUEST_REPLY: u16 = opcode(0x01, 0x000B);
pub const HCI_LINK_KEY_REQUEST_NEGATIVE_REPLY: u16 = opcode(0x01, 0x000C);
pub const HCI_PIN_CODE_REQUEST_NEGATIVE_REPLY: u16 = opcode(0x01, 0x000E);
pub const HCI_AUTHENTICATION_REQUESTED: u16 = opcode(0x01, 0x0011);
pub const HCI_SET_CONNECTION_ENCRYPTION: u16 = opcode(0x01, 0x0013);
pub const HCI_IO_CAPABILITY_REQUEST_REPLY: u16 = opcode(0x01, 0x002B);
pub const HCI_USER_CONFIRMATION_REQUEST_REPLY: u16 = opcode(0x01, 0x002C);
pub const HCI_USER_CONFIRMATION_REQUEST_NEGATIVE_REPLY: u16 = opcode(0x01, 0x002D);
pub const HCI_USER_PASSKEY_REQUEST_NEGATIVE_REPLY: u16 = opcode(0x01, 0x002F);
pub const HCI_IO_CAPABILITY_REQUEST_NEGATIVE_REPLY: u16 = opcode(0x01, 0x0034);
pub const HCI_SET_EVENT_MASK: u16 = opcode(0x03, 0x0001);
pub const HCI_RESET: u16 = opcode(0x03, 0x0003);
pub const HCI_WRITE_SCAN_ENABLE: u16 = opcode(0x03, 0x001A);
pub const HCI_WRITE_CLASS_OF_DEVICE: u16 = opcode(0x03, 0x0024);
pub const HCI_WRITE_INQUIRY_MODE: u16 = opcode(0x03, 0x0045);
pub const HCI_WRITE_SIMPLE_PAIRING_MODE: u16 = opcode(0x03, 0x0056);
pub const HCI_WRITE_LE_HOST_SUPPORT: u16 = opcode(0x03, 0x006D);
pub const HCI_READ_BUFFER_SIZE: u16 = opcode(0x04, 0x0005);
pub const HCI_READ_BD_ADDR: u16 = opcode(0x04, 0x0009);

pub const HCI_LE_SET_EVENT_MASK: u16 = opcode(0x08, 0x0001);
pub const HCI_LE_READ_BUFFER_SIZE: u16 = opcode(0x08, 0x0002);
pub const HCI_LE_SET_SCAN_PARAMETERS: u16 = opcode(0x08, 0x000B);
pub const HCI_LE_SET_SCAN_ENABLE: u16 = opcode(0x08, 0x000C);
pub const HCI_LE_CREATE_CONNECTION: u16 = opcode(0x08, 0x000D);
pub const HCI_LE_CREATE_CONNECTION_CANCEL: u16 = opcode(0x08, 0x000E);
pub const HCI_LE_CONNECTION_UPDATE: u16 = opcode(0x08, 0x0013);
pub const HCI_LE_RAND: u16 = opcode(0x08, 0x0018);
pub const HCI_LE_START_ENCRYPTION: u16 = opcode(0x08, 0x0019);

/// Broadcom vendor commands (OGF 0x3F), for the Apple Silicon combo chips' transport: the
/// controller address the device tree names, optional beamforming calibration (`0xFD97`),
/// and the calibration (`.ptb`) upload (`0xFE0D` chunked on 4378/4387/4388, `0xFD98` on 4377).
pub const HCI_BCM_WRITE_BD_ADDR: u16 = opcode(0x3F, 0x0001);
pub const HCI_BCM_WRITE_CAL: u16 = opcode(0x3F, 0x0197);
pub const HCI_BCM_WRITE_PTB_4377: u16 = opcode(0x3F, 0x0198);
pub const HCI_BCM_WRITE_PTB: u16 = opcode(0x3F, 0x020D);

/// The General Inquiry Access Code, least significant byte first.
pub const GIAC: [u8; 3] = [0x33, 0x8B, 0x9E];

pub const EVT_INQUIRY_COMPLETE: u8 = 0x01;
pub const EVT_CONNECTION_COMPLETE: u8 = 0x03;
pub const EVT_CONNECTION_REQUEST: u8 = 0x04;
pub const EVT_DISCONNECTION_COMPLETE: u8 = 0x05;
pub const EVT_AUTHENTICATION_COMPLETE: u8 = 0x06;
pub const EVT_ENCRYPTION_CHANGE: u8 = 0x08;
pub const EVT_COMMAND_COMPLETE: u8 = 0x0E;
pub const EVT_COMMAND_STATUS: u8 = 0x0F;
pub const EVT_NUM_COMPLETED_PACKETS: u8 = 0x13;
pub const EVT_PIN_CODE_REQUEST: u8 = 0x16;
pub const EVT_LINK_KEY_REQUEST: u8 = 0x17;
pub const EVT_LINK_KEY_NOTIFICATION: u8 = 0x18;
pub const EVT_IO_CAPABILITY_REQUEST: u8 = 0x31;
pub const EVT_EXTENDED_INQUIRY_RESULT: u8 = 0x2F;
pub const EVT_ENCRYPTION_KEY_REFRESH_COMPLETE: u8 = 0x30;
pub const EVT_USER_CONFIRMATION_REQUEST: u8 = 0x33;
pub const EVT_USER_PASSKEY_REQUEST: u8 = 0x34;
pub const EVT_SIMPLE_PAIRING_COMPLETE: u8 = 0x36;
pub const EVT_USER_PASSKEY_NOTIFICATION: u8 = 0x3B;
pub const EVT_LE_META: u8 = 0x3E;

pub const LE_SUB_CONNECTION_COMPLETE: u8 = 0x01;
pub const LE_SUB_ADVERTISING_REPORT: u8 = 0x02;

/// Link types of Connection Complete.
pub const LINK_ACL: u8 = 0x01;

/// Reasons for a disconnection: the peer did not prove itself, or this host is done with it.
pub const ERR_AUTHENTICATION_FAILURE: u8 = 0x05;
pub const ERR_REMOTE_USER_TERMINATED: u8 = 0x13;
/// Host rejection for unmet authentication or pairing requirements (Vol 1 Part F 2.14).
pub const ERR_REJECTED_SECURITY: u8 = 0x0E;

/// `Pairing Not Allowed`: the reason given when a pairing is refused.
pub const ERR_PAIRING_NOT_ALLOWED: u8 = 0x18;

/// ACL packet boundary flags.
pub const PB_FIRST_NON_FLUSHABLE: u8 = 0b00;
pub const PB_CONTINUING: u8 = 0b01;
pub const PB_FIRST_FLUSHABLE: u8 = 0b10;

/// Bluetooth device address, least significant byte first as HCI carries it.
pub type BdAddr = [u8; 6];

/// A command packet: opcode, parameter length, parameters.
pub fn command_packet(opcode: u16, params: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(3 + params.len());
    p.extend_from_slice(&opcode.to_le_bytes());
    p.push(params.len() as u8);
    p.extend_from_slice(params);
    p
}

/// An ACL packet: 12-bit handle with its boundary and broadcast flags, length, data.
pub fn acl_packet(handle: u16, pb: u8, data: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(4 + data.len());
    p.extend_from_slice(&(handle & 0x0FFF | u16::from(pb & 3) << 12).to_le_bytes());
    p.extend_from_slice(&(data.len() as u16).to_le_bytes());
    p.extend_from_slice(data);
    p
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AclHeader {
    pub handle: u16,
    pub pb: u8,
}

/// One complete ACL packet: its header and data.
pub fn parse_acl(b: &[u8]) -> Option<(AclHeader, &[u8])> {
    if b.len() < 4 {
        return None;
    }
    let hf = le16(b, 0);
    let len = usize::from(le16(b, 2));
    (b.len() == 4 + len).then(|| (AclHeader { handle: hf & 0x0FFF, pb: (hf >> 12 & 3) as u8 }, &b[4..]))
}

pub fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn addr(b: &[u8], at: usize) -> BdAddr {
    let mut a = [0; 6];
    a.copy_from_slice(&b[at..at + 6]);
    a
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HciEvent<'a> {
    CommandComplete { opcode: u16, ret: &'a [u8] },
    CommandStatus { status: u8, opcode: u16 },
    ConnectionComplete { status: u8, handle: u16, addr: BdAddr, link_type: u8 },
    ConnectionRequest { addr: BdAddr, class: u32, link_type: u8 },
    DisconnectionComplete { status: u8, handle: u16, reason: u8 },
    AuthenticationComplete { status: u8, handle: u16 },
    EncryptionChange { status: u8, handle: u16, enabled: bool },
    /// `(handle, completed)` pairs, 4 bytes each.
    NumCompletedPackets { pairs: &'a [u8] },
    PinCodeRequest { addr: BdAddr },
    LinkKeyRequest { addr: BdAddr },
    LinkKeyNotification { addr: BdAddr, key: [u8; 16], key_type: u8 },
    IoCapabilityRequest { addr: BdAddr },
    UserConfirmationRequest { addr: BdAddr, value: u32 },
    UserPasskeyRequest { addr: BdAddr },
    UserPasskeyNotification { addr: BdAddr, passkey: u32 },
    SimplePairingComplete { status: u8, addr: BdAddr },
    InquiryComplete { status: u8 },
    /// One device answering an inquiry, with its Extended Inquiry Response data.
    ExtendedInquiryResult { addr: BdAddr, class: u32, rssi: i8, eir: &'a [u8] },
    EncryptionKeyRefresh { status: u8, handle: u16 },
    /// LE Connection Complete; `role` 0 is central.
    LeConnectionComplete { status: u8, handle: u16, role: u8, addr_type: u8, addr: BdAddr },
    /// LE Advertising Report: walk `reports` with [`adv_reports`].
    LeAdvertisingReport { count: u8, reports: &'a [u8] },
    Other { code: u8, params: &'a [u8] },
}

/// One complete event packet: code, parameter length, parameters.
pub fn parse_event(b: &[u8]) -> Option<HciEvent<'_>> {
    if b.len() < 2 || b.len() != 2 + usize::from(b[1]) {
        return None;
    }
    let (code, p) = (b[0], &b[2..]);
    let need = |n: usize| (p.len() >= n).then_some(());
    Some(match code {
        EVT_COMMAND_COMPLETE => {
            need(3)?;
            HciEvent::CommandComplete { opcode: le16(p, 1), ret: &p[3..] }
        }
        EVT_COMMAND_STATUS => {
            need(4)?;
            HciEvent::CommandStatus { status: p[0], opcode: le16(p, 2) }
        }
        EVT_CONNECTION_COMPLETE => {
            need(11)?;
            HciEvent::ConnectionComplete { status: p[0], handle: le16(p, 1) & 0x0FFF, addr: addr(p, 3), link_type: p[9] }
        }
        EVT_CONNECTION_REQUEST => {
            need(10)?;
            HciEvent::ConnectionRequest { addr: addr(p, 0), class: u32::from_le_bytes([p[6], p[7], p[8], 0]), link_type: p[9] }
        }
        EVT_DISCONNECTION_COMPLETE => {
            need(4)?;
            HciEvent::DisconnectionComplete { status: p[0], handle: le16(p, 1) & 0x0FFF, reason: p[3] }
        }
        EVT_AUTHENTICATION_COMPLETE => {
            need(3)?;
            HciEvent::AuthenticationComplete { status: p[0], handle: le16(p, 1) & 0x0FFF }
        }
        EVT_ENCRYPTION_CHANGE => {
            need(4)?;
            HciEvent::EncryptionChange { status: p[0], handle: le16(p, 1) & 0x0FFF, enabled: p[3] != 0 }
        }
        EVT_NUM_COMPLETED_PACKETS => {
            need(1)?;
            let n = usize::from(p[0]);
            need(1 + 4 * n)?;
            HciEvent::NumCompletedPackets { pairs: &p[1..1 + 4 * n] }
        }
        EVT_PIN_CODE_REQUEST | EVT_LINK_KEY_REQUEST | EVT_IO_CAPABILITY_REQUEST | EVT_USER_PASSKEY_REQUEST => {
            need(6)?;
            let a = addr(p, 0);
            match code {
                EVT_PIN_CODE_REQUEST => HciEvent::PinCodeRequest { addr: a },
                EVT_LINK_KEY_REQUEST => HciEvent::LinkKeyRequest { addr: a },
                EVT_USER_PASSKEY_REQUEST => HciEvent::UserPasskeyRequest { addr: a },
                _ => HciEvent::IoCapabilityRequest { addr: a },
            }
        }
        EVT_USER_PASSKEY_NOTIFICATION => {
            need(10)?;
            HciEvent::UserPasskeyNotification { addr: addr(p, 0), passkey: u32::from_le_bytes([p[6], p[7], p[8], p[9]]) }
        }
        EVT_SIMPLE_PAIRING_COMPLETE => {
            need(7)?;
            HciEvent::SimplePairingComplete { status: p[0], addr: addr(p, 1) }
        }
        EVT_INQUIRY_COMPLETE => {
            need(1)?;
            HciEvent::InquiryComplete { status: p[0] }
        }
        EVT_EXTENDED_INQUIRY_RESULT => {
            // Num_Responses (always 1), address, page scan mode, reserved, class, clock offset,
            // RSSI, then up to 240 bytes of EIR.
            need(15)?;
            let class = u32::from_le_bytes([p[9], p[10], p[11], 0]);
            HciEvent::ExtendedInquiryResult { addr: addr(p, 1), class, rssi: p[14] as i8, eir: &p[15..] }
        }
        EVT_ENCRYPTION_KEY_REFRESH_COMPLETE => {
            need(3)?;
            HciEvent::EncryptionKeyRefresh { status: p[0], handle: le16(p, 1) & 0x0FFF }
        }
        EVT_LE_META => {
            need(1)?;
            match p[0] {
                LE_SUB_CONNECTION_COMPLETE => {
                    need(19)?;
                    HciEvent::LeConnectionComplete { status: p[1], handle: le16(p, 2) & 0x0FFF, role: p[4], addr_type: p[5], addr: addr(p, 6) }
                }
                LE_SUB_ADVERTISING_REPORT => {
                    need(2)?;
                    HciEvent::LeAdvertisingReport { count: p[1], reports: &p[2..] }
                }
                _ => HciEvent::Other { code, params: p },
            }
        }
        EVT_LINK_KEY_NOTIFICATION => {
            need(23)?;
            let mut key = [0; 16];
            key.copy_from_slice(&p[6..22]);
            HciEvent::LinkKeyNotification { addr: addr(p, 0), key, key_type: p[22] }
        }
        EVT_USER_CONFIRMATION_REQUEST => {
            need(10)?;
            HciEvent::UserConfirmationRequest { addr: addr(p, 0), value: u32::from_le_bytes([p[6], p[7], p[8], p[9]]) }
        }
        code => HciEvent::Other { code, params: p },
    })
}

/// One device in an LE Advertising Report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdvReport<'a> {
    pub event_type: u8,
    pub addr_type: u8,
    pub addr: BdAddr,
    /// Advertising data: the same length/type/value structures as EIR.
    pub data: &'a [u8],
    pub rssi: i8,
}

/// The reports of an LE Advertising Report, each one bounds-checked; a report that runs past
/// the event ends the walk.
pub fn adv_reports(count: u8, mut b: &[u8]) -> impl Iterator<Item = AdvReport<'_>> {
    (0..count).map_while(move |_| {
        let len = usize::from(*b.get(8)?);
        let r = b.get(..10 + len)?;
        b = &b[10 + len..];
        Some(AdvReport { event_type: r[0], addr_type: r[1], addr: addr(r, 2), data: &r[9..9 + len], rssi: r[9 + len] as i8 })
    })
}

/// The `(handle, completed)` pairs of a Number Of Completed Packets event.
pub fn completed_pairs(pairs: &[u8]) -> impl Iterator<Item = (u16, u16)> + '_ {
    pairs.chunks_exact(4).map(|c| (le16(c, 0) & 0x0FFF, le16(c, 2)))
}

/// Which HCI packet a byte stream carries; its header says how long each packet is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamKind {
    /// 2-byte header, 1-byte length.
    Event,
    /// 4-byte header, 2-byte length.
    Acl,
}

/// Joins USB transfers into whole HCI packets: a packet may span transfers (an event larger
/// than the interrupt endpoint's packet size), and one transfer may end one packet and begin
/// the next. Memory is bounded by the largest length the header can name (255 + 2 bytes for an
/// event, 65535 + 4 for ACL).
#[derive(Clone, Debug)]
pub struct PacketAssembler {
    kind: StreamKind,
    buf: Vec<u8>,
}

impl PacketAssembler {
    pub const fn new(kind: StreamKind) -> Self {
        Self { kind, buf: Vec::new() }
    }

    fn packet_len(&self) -> Option<usize> {
        match self.kind {
            StreamKind::Event if self.buf.len() >= 2 => Some(2 + usize::from(self.buf[1])),
            StreamKind::Acl if self.buf.len() >= 4 => Some(4 + usize::from(le16(&self.buf, 2))),
            _ => None,
        }
    }

    /// Adds one transfer's bytes and hands out every packet they complete.
    pub fn push(&mut self, chunk: &[u8], out: &mut impl FnMut(&[u8])) {
        self.buf.extend_from_slice(chunk);
        while let Some(len) = self.packet_len().filter(|&len| self.buf.len() >= len) {
            out(&self.buf[..len]);
            self.buf.drain(..len);
        }
    }

    /// Bytes of an unfinished packet.
    pub fn pending(&self) -> usize {
        self.buf.len()
    }
}
