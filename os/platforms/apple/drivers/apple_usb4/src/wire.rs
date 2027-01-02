//! Control packets: layout, checksums and route strings (USB4 5.1.2, 6.2, 6.4.2, appendix A).
//!
//! Packets are handled as doublewords, as the specification draws them. The byte order in a ring
//! buffer belongs to the transport.

use core::fmt;

/// Largest payload: two route words, one address word, 60 data words and the CRC.
pub const MAX_PAYLOAD_DW: usize = 64;
/// Most configuration words one request may carry.
pub const MAX_DATA_DW: usize = 60;
/// Smallest payload: two route words and the CRC.
const MIN_PAYLOAD_DW: usize = 3;
/// Bit 63 of a route string: the packet travels to the connection manager.
const TO_MANAGER: u32 = 1 << 31;

/// Packet types (the PDF field of the header).
pub mod pdf {
    pub const READ: u8 = 1;
    pub const WRITE: u8 = 2;
    pub const NOTIFICATION: u8 = 3;
    pub const NOTIFICATION_ACK: u8 = 4;
    pub const HOT_PLUG: u8 = 5;
    pub const INTER_DOMAIN_REQUEST: u8 = 6;
    pub const INTER_DOMAIN_RESPONSE: u8 = 7;
    pub const ENHANCED_NOTIFICATION_ACK: u8 = 8;
}

/// Notification event codes (USB4 table 6-12).
pub mod event {
    pub const ERR_CONN: u8 = 0;
    pub const ERR_LINK: u8 = 1;
    pub const ERR_ADDR: u8 = 2;
    pub const ERR_ADP: u8 = 4;
    pub const HP_ACK: u8 = 7;
    pub const ERR_ENUM: u8 = 8;
    pub const ERR_NUA: u8 = 9;
    pub const ERR_LEN: u8 = 11;
    pub const ERR_HEC: u8 = 12;
    pub const ERR_FC: u8 = 13;
    pub const ERR_PLUG: u8 = 14;
    pub const ERR_LOCK: u8 = 15;
    pub const DP_BW: u8 = 32;
    pub const PCIE_WAKE: u8 = 35;
    pub const DP_CON_CHANGE: u8 = 36;
    pub const DPTX_DISCOVERY: u8 = 37;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireError {
    /// The payload length does not fit the packet type.
    Length,
    Checksum,
    /// The header check byte is wrong, or the header is not that of a control packet.
    Header,
    UnknownType(u8),
    /// The route string has a gap, or names more than a router can.
    Route,
    /// A data size, address or adapter number out of range.
    Range,
}

/// One byte's step of the reflected polynomial 1EDC6F41h.
const CRC32C: [u32; 256] = {
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        let mut crc = byte as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc >> 1) ^ if crc & 1 != 0 { 0x82f6_3b78 } else { 0 };
            bit += 1;
        }
        table[byte] = crc;
        byte += 1;
    }
    table
};

/// CRC-32C over whole doublewords, most significant byte first (USB4 table 6-1).
pub fn crc32c(words: &[u32]) -> u32 {
    let mut crc = u32::MAX;
    for word in words {
        for byte in word.to_be_bytes() {
            crc = (crc >> 8) ^ CRC32C[(crc as u8 ^ byte) as usize];
        }
    }
    !crc
}

/// The header check byte over header bits 31:8 (USB4 5.1.2.1.1).
fn hec(header: u32) -> u8 {
    let mut crc = 0u8;
    for byte in &header.to_be_bytes()[..3] {
        crc ^= byte;
        for _ in 0..8 {
            crc = (crc << 1) ^ if crc & 0x80 != 0 { 0x07 } else { 0 };
        }
    }
    crc ^ 0x55
}

/// The position of a router in the tree: the downstream adapter taken at each level, from the host
/// router (level 0, low byte) down.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Route(u64);

impl Route {
    pub const HOST: Route = Route(0);
    /// Deepest router below the host router.
    pub const MAX_DEPTH: usize = 5;
    const LEVELS: usize = 7;

    /// Reads a TopologyID. Reserved bits are ignored; a gap between levels is refused.
    pub fn from_words(high: u32, low: u32) -> Result<Route, WireError> {
        let raw = ((high as u64) << 32 | low as u64) & 0x003f_3f3f_3f3f_3f3f;
        let route = Route(raw);
        if (route.depth()..Self::LEVELS).any(|level| route.adapter_at(level) != 0) {
            return Err(WireError::Route);
        }
        Ok(route)
    }

    pub fn high(self) -> u32 {
        (self.0 >> 32) as u32
    }

    pub fn low(self) -> u32 {
        self.0 as u32
    }

    /// Links between this router and the host router.
    pub fn depth(self) -> usize {
        (0..Self::LEVELS).position(|level| self.adapter_at(level) == 0).unwrap_or(Self::LEVELS)
    }

    /// The adapter a packet for this route leaves by at `level`; 0 at and past its own depth.
    pub fn adapter_at(self, level: usize) -> u8 {
        if level < Self::LEVELS { (self.0 >> (level * 8)) as u8 } else { 0 }
    }

    /// The router behind `adapter`, or `None` past the deepest level.
    pub fn child(self, adapter: u8) -> Option<Route> {
        let depth = self.depth();
        if depth >= Self::MAX_DEPTH || adapter == 0 || adapter > 63 {
            return None;
        }
        Some(Route(self.0 | (adapter as u64) << (depth * 8)))
    }

    /// The router above and its adapter towards this one.
    pub fn parent(self) -> Option<(Route, u8)> {
        let level = self.depth().checked_sub(1)?;
        Some((self.truncated(level), self.adapter_at(level)))
    }

    /// The first `depth` levels of the route.
    pub fn truncated(self, depth: usize) -> Route {
        Route(self.0 & ((1u64 << (depth.min(Self::LEVELS) * 8)) - 1))
    }

    /// Whether this router is `top` or sits below it.
    pub fn is_within(self, top: Route) -> bool {
        self.truncated(top.depth()) == top
    }
}

impl fmt::Debug for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("host")?;
        (0..self.depth()).try_for_each(|level| write!(f, "/{}", self.adapter_at(level)))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Space {
    Path,
    Adapter,
    Router,
    Counters,
}

/// The address word of a read or write, repeated in its response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Access {
    pub space: Space,
    pub adapter: u8,
    /// Doubleword address, 13 bits.
    pub address: u16,
    pub count: u8,
    /// Two bits that tie a response to its request.
    pub sequence: u8,
}

impl Access {
    fn encode(self) -> Result<u32, WireError> {
        if self.count as usize > MAX_DATA_DW
            || self.address > 0x1fff
            || self.adapter > 63
            || self.sequence > 3
        {
            return Err(WireError::Range);
        }
        Ok(self.address as u32
            | (self.count as u32) << 13
            | (self.adapter as u32) << 19
            | (self.space as u32) << 25
            | (self.sequence as u32) << 27)
    }

    fn decode(word: u32) -> Result<Access, WireError> {
        let count = (word >> 13 & 0x3f) as u8;
        if count as usize > MAX_DATA_DW {
            return Err(WireError::Range);
        }
        Ok(Access {
            space: match word >> 25 & 3 {
                0 => Space::Path,
                1 => Space::Adapter,
                2 => Space::Router,
                _ => Space::Counters,
            },
            adapter: (word >> 19 & 0x3f) as u8,
            address: (word & 0x1fff) as u16,
            count,
            sequence: (word >> 27 & 3) as u8,
        })
    }
}

/// Which hot-plug event a notification acknowledges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlugAck {
    None,
    Plug,
    Unplug,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Notification {
    /// One of [`event`].
    pub code: u8,
    /// Most often the adapter concerned, 6 bits.
    pub info: u8,
    pub sequence: bool,
    pub ack: PlugAck,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Body<'a> {
    ReadRequest(Access),
    ReadResponse(Access, &'a [u32]),
    WriteRequest(Access, &'a [u32]),
    WriteResponse(Access),
    Notification(Notification),
    NotificationAck,
    EnhancedNotificationAck { sequence: bool },
    HotPlug { adapter: u8, unplug: bool },
    InterDomainRequest(&'a [u32]),
    InterDomainResponse(&'a [u32]),
}

/// A checked control packet. Reads and writes use one type each way, so `to_manager` also tells a
/// response from a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet<'a> {
    pub route: Route,
    pub to_manager: bool,
    pub body: Body<'a>,
}

/// A control packet as a transport carries it: its type and its payload with the CRC.
#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
    pdf: u8,
    len: usize,
    words: [u32; MAX_PAYLOAD_DW],
}

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Frame(pdf {}, {:08x?})", self.pdf, self.payload())
    }
}

impl Frame {
    /// Takes a received payload as it is; [`Frame::decode`] judges it.
    pub fn from_payload(pdf: u8, payload: &[u32]) -> Result<Frame, WireError> {
        let mut words = [0; MAX_PAYLOAD_DW];
        words.get_mut(..payload.len()).ok_or(WireError::Length)?.copy_from_slice(payload);
        Ok(Frame { pdf, len: payload.len(), words })
    }

    /// Takes a received packet with its transport header, for a transport that delivers it.
    pub fn from_packet(packet: &[u32]) -> Result<Frame, WireError> {
        let (&header, payload) = packet.split_first().ok_or(WireError::Length)?;
        // Control packets use hop 0 with SuppID clear; bits 26:23 are reserved and ignored.
        if header as u8 != hec(header) || header & 0x087f_0000 != 0 {
            return Err(WireError::Header);
        }
        let bytes = match header >> 8 & 0xff {
            0 => 256,
            bytes => bytes as usize,
        };
        if bytes != payload.len() * 4 {
            return Err(WireError::Length);
        }
        Frame::from_payload((header >> 28) as u8, payload)
    }

    pub fn pdf(&self) -> u8 {
        self.pdf
    }

    pub fn payload(&self) -> &[u32] {
        &self.words[..self.len]
    }

    /// The transport header, for a transport that has to supply it.
    pub fn header(&self) -> u32 {
        let header = (self.pdf as u32) << 28 | ((self.len * 4) as u32 & 0xff) << 8;
        header | hec(header) as u32
    }

    fn push(&mut self, word: u32) {
        self.words[self.len] = word;
        self.len += 1;
    }

    pub fn encode(packet: &Packet) -> Result<Frame, WireError> {
        let (pdf, first, data): (u8, Option<u32>, &[u32]) = match packet.body {
            Body::ReadRequest(access) => (pdf::READ, Some(access.encode()?), &[]),
            Body::ReadResponse(access, data) => (pdf::READ, Some(access.encode()?), data),
            Body::WriteRequest(access, data) => (pdf::WRITE, Some(access.encode()?), data),
            Body::WriteResponse(access) => (pdf::WRITE, Some(access.encode()?), &[]),
            Body::Notification(note) => {
                if note.info > 63 {
                    return Err(WireError::Range);
                }
                let ack = match note.ack {
                    PlugAck::None => 0,
                    PlugAck::Plug => 2,
                    PlugAck::Unplug => 3,
                };
                let word = note.code as u32
                    | (note.info as u32) << 8
                    | (note.sequence as u32) << 14
                    | ack << 30;
                (pdf::NOTIFICATION, Some(word), &[])
            }
            Body::NotificationAck => (pdf::NOTIFICATION_ACK, None, &[]),
            Body::EnhancedNotificationAck { sequence } => {
                (pdf::ENHANCED_NOTIFICATION_ACK, Some(sequence as u32), &[])
            }
            Body::HotPlug { adapter, unplug } => {
                if adapter > 63 {
                    return Err(WireError::Range);
                }
                (pdf::HOT_PLUG, Some(adapter as u32 | (unplug as u32) << 31), &[])
            }
            Body::InterDomainRequest(data) => (pdf::INTER_DOMAIN_REQUEST, None, data),
            Body::InterDomainResponse(data) => (pdf::INTER_DOMAIN_RESPONSE, None, data),
        };
        match packet.body {
            Body::ReadResponse(access, data) | Body::WriteRequest(access, data)
                if access.count as usize != data.len() =>
            {
                return Err(WireError::Length)
            }
            _ => {}
        }
        if data.len() > MAX_DATA_DW {
            return Err(WireError::Length);
        }
        let mut frame = Frame { pdf, len: 0, words: [0; MAX_PAYLOAD_DW] };
        frame.push(packet.route.high() | if packet.to_manager { TO_MANAGER } else { 0 });
        frame.push(packet.route.low());
        for &word in first.iter().chain(data) {
            frame.push(word);
        }
        frame.push(crc32c(frame.payload()));
        Ok(frame)
    }

    /// Checks length, CRC, route and fields. Reserved bits are ignored, as a receiver must
    /// (USB4 table 5-1); reserved values are refused.
    pub fn decode(&self) -> Result<Packet<'_>, WireError> {
        let payload = self.payload();
        if payload.len() < MIN_PAYLOAD_DW {
            return Err(WireError::Length);
        }
        let (covered, crc) = payload.split_at(payload.len() - 1);
        if crc32c(covered) != crc[0] {
            return Err(WireError::Checksum);
        }
        let to_manager = covered[0] & TO_MANAGER != 0;
        let route = Route::from_words(covered[0], covered[1])?;
        let control = &covered[2..];
        let only = || match control {
            [word] => Ok(*word),
            _ => Err(WireError::Length),
        };
        let with_data = || {
            let (&word, data) = control.split_first().ok_or(WireError::Length)?;
            let access = Access::decode(word)?;
            if access.count as usize != data.len() {
                return Err(WireError::Length);
            }
            Ok((access, data))
        };
        let body = match (self.pdf, to_manager) {
            (pdf::READ, false) => Body::ReadRequest(Access::decode(only()?)?),
            (pdf::READ, true) => with_data().map(|(access, data)| Body::ReadResponse(access, data))?,
            (pdf::WRITE, false) => {
                with_data().map(|(access, data)| Body::WriteRequest(access, data))?
            }
            (pdf::WRITE, true) => Body::WriteResponse(Access::decode(only()?)?),
            (pdf::NOTIFICATION, _) => {
                let word = only()?;
                Body::Notification(Notification {
                    code: word as u8,
                    info: (word >> 8 & 0x3f) as u8,
                    sequence: word & 1 << 14 != 0,
                    ack: match word >> 30 {
                        0 => PlugAck::None,
                        2 => PlugAck::Plug,
                        3 => PlugAck::Unplug,
                        _ => return Err(WireError::Range),
                    },
                })
            }
            (pdf::NOTIFICATION_ACK, _) if control.is_empty() => Body::NotificationAck,
            (pdf::NOTIFICATION_ACK, _) => return Err(WireError::Length),
            (pdf::ENHANCED_NOTIFICATION_ACK, _) => {
                Body::EnhancedNotificationAck { sequence: only()? & 1 != 0 }
            }
            (pdf::HOT_PLUG, _) => {
                let word = only()?;
                Body::HotPlug { adapter: (word & 0x3f) as u8, unplug: word >> 31 != 0 }
            }
            (pdf::INTER_DOMAIN_REQUEST, _) => Body::InterDomainRequest(control),
            (pdf::INTER_DOMAIN_RESPONSE, _) => Body::InterDomainResponse(control),
            (other, _) => return Err(WireError::UnknownType(other)),
        };
        Ok(Packet { route, to_manager, body })
    }
}
