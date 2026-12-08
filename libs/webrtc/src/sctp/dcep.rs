//! RFC 8832 WebRTC Data Channel Establishment Protocol (DCEP, SCTP PPID 50).
//! Zero panics on untrusted input.

pub const PPID_DCEP: u32 = 50;
pub const PPID_STRING: u32 = 51;
pub const PPID_BINARY: u32 = 53;
pub const PPID_STRING_EMPTY: u32 = 56;
pub const PPID_BINARY_EMPTY: u32 = 57;

pub const MSG_ACK: u8 = 0x02;
pub const MSG_OPEN: u8 = 0x03;

/// RFC 8832 §5.1 channel types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ChannelType {
    ReliableOrdered = 0x00,
    ReliableUnordered = 0x80,
    PartialRexmitOrdered = 0x01,
    PartialRexmitUnordered = 0x81,
    PartialTimedOrdered = 0x02,
    PartialTimedUnordered = 0x82,
}

impl ChannelType {
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            0x00 => Some(Self::ReliableOrdered),
            0x80 => Some(Self::ReliableUnordered),
            0x01 => Some(Self::PartialRexmitOrdered),
            0x81 => Some(Self::PartialRexmitUnordered),
            0x02 => Some(Self::PartialTimedOrdered),
            0x82 => Some(Self::PartialTimedUnordered),
            _ => None,
        }
    }

    pub fn is_unordered(self) -> bool {
        (self as u8) & 0x80 != 0
    }

    pub fn from_params(ordered: bool, max_retransmits: Option<u16>, max_packet_life_time_ms: Option<u32>) -> (Self, u32) {
        if let Some(r) = max_retransmits {
            let ct = if ordered { Self::PartialRexmitOrdered } else { Self::PartialRexmitUnordered };
            (ct, u32::from(r))
        } else if let Some(ms) = max_packet_life_time_ms {
            let ct = if ordered { Self::PartialTimedOrdered } else { Self::PartialTimedUnordered };
            (ct, ms)
        } else {
            let ct = if ordered { Self::ReliableOrdered } else { Self::ReliableUnordered };
            (ct, 0)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DcepOpen {
    pub channel_type: ChannelType,
    pub priority: u16,
    pub reliability_param: u32,
    pub label: String,
    pub protocol: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DcepMessage {
    Open(DcepOpen),
    Ack,
}

/// Encodes a RFC 8832 `DATA_CHANNEL_OPEN` message.
pub fn encode_open(open: &DcepOpen) -> Option<Vec<u8>> {
    let label_len = u16::try_from(open.label.len()).ok()?;
    let proto_len = u16::try_from(open.protocol.len()).ok()?;
    if usize::from(label_len) + usize::from(proto_len) > 16_384 {
        return None;
    }
    let mut out = Vec::with_capacity(12 + open.label.len() + open.protocol.len());
    out.push(MSG_OPEN);
    out.push(open.channel_type as u8);
    out.extend_from_slice(&open.priority.to_be_bytes());
    out.extend_from_slice(&open.reliability_param.to_be_bytes());
    out.extend_from_slice(&label_len.to_be_bytes());
    out.extend_from_slice(&proto_len.to_be_bytes());
    out.extend_from_slice(open.label.as_bytes());
    out.extend_from_slice(open.protocol.as_bytes());
    Some(out)
}

/// Encodes a RFC 8832 `DATA_CHANNEL_ACK` message.
pub fn encode_ack() -> Vec<u8> {
    vec![MSG_ACK]
}

/// Decodes a DCEP message (PPID 50). Never panics on malformed input.
pub fn decode(bytes: &[u8]) -> Option<DcepMessage> {
    let &msg_type = bytes.first()?;
    match msg_type {
        MSG_ACK if bytes.len() == 1 => Some(DcepMessage::Ack),
        MSG_OPEN if bytes.len() >= 12 => {
            let channel_type = ChannelType::from_byte(bytes[1])?;
            let priority = u16::from_be_bytes([bytes[2], bytes[3]]);
            let reliability_param = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            let label_len = usize::from(u16::from_be_bytes([bytes[8], bytes[9]]));
            let proto_len = usize::from(u16::from_be_bytes([bytes[10], bytes[11]]));
            let label_end = 12usize.checked_add(label_len)?;
            let proto_end = label_end.checked_add(proto_len)?;
            if proto_end != bytes.len() {
                return None;
            }
            let label = std::str::from_utf8(bytes.get(12..label_end)?).ok()?.to_string();
            let protocol = std::str::from_utf8(bytes.get(label_end..proto_end)?).ok()?.to_string();
            Some(DcepMessage::Open(DcepOpen {
                channel_type,
                priority,
                reliability_param,
                label,
                protocol,
            }))
        }
        _ => None,
    }
}
