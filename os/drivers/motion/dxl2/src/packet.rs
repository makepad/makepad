//! Packets: `FF FF FD 00 | ID | Length (2) | Instruction | Parameters | CRC (2)`.
//!
//! Length counts every byte after itself. The bytes from the instruction to the last parameter
//! are stuffed: one `FD` follows every `FF FF FD`. The CRC covers the stuffed bytes.

use crate::bus::{SyncReadKind, SyncWriteAllowed};
use crate::crc::crc16;
use crate::{DxlError, IdSet};

pub const HEADER: [u8; 4] = [0xff, 0xff, 0xfd, 0x00];
pub const BROADCAST: u8 = 0xfe;
pub const MAX_ID: u8 = 252;
/// Holds a joined reply of 31 devices with 12 bytes each.
pub const MAX_PACKET: usize = 512;

/// Bytes before the instruction.
pub(crate) const PREFIX: usize = 7;
const CRC_LEN: usize = 2;

pub const PING: u8 = 0x01;
pub const READ: u8 = 0x02;
pub(crate) const WRITE: u8 = 0x03;
pub(crate) const REBOOT: u8 = 0x08;
pub(crate) const STATUS: u8 = 0x55;
pub const SYNC_READ: u8 = 0x82;
pub(crate) const SYNC_WRITE: u8 = 0x83;
pub(crate) const FAST_SYNC_READ: u8 = 0x8a;

/// The error byte of a status reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status(pub u8);

impl Status {
    /// Hardware Error Status of the device is not zero. The reply itself is still good.
    pub fn alert(self) -> bool {
        self.0 & 0x80 != 0
    }

    pub fn check(self) -> Result<Self, DxlError> {
        let code = match self.0 & 0x7f {
            0 => return Ok(self),
            1 => StatusCode::Failed,
            2 => StatusCode::UnknownInstruction,
            3 => StatusCode::Crc,
            4 => StatusCode::OutOfRange,
            5 => StatusCode::DataTooShort,
            6 => StatusCode::BeyondLimit,
            7 => StatusCode::AccessRefused,
            other => StatusCode::Other(other),
        };
        Err(DxlError::Device { code, alert: self.alert() })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusCode {
    Failed,
    UnknownInstruction,
    Crc,
    OutOfRange,
    DataTooShort,
    BeyondLimit,
    /// Read-only, write-only, or locked while torque is on.
    AccessRefused,
    Other(u8),
}

/// One device's answer to a read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Item<'a> {
    pub id: u8,
    pub status: Status,
    pub data: &'a [u8],
}

pub fn check_device_id(id: u8) -> Result<(), DxlError> {
    match id {
        0..=MAX_ID => Ok(()),
        BROADCAST => Err(DxlError::BroadcastForbidden),
        _ => Err(DxlError::InvalidId(id)),
    }
}

pub(crate) fn check_id_list(ids: &[u8]) -> Result<(), DxlError> {
    let mut seen = IdSet::default();
    for &id in ids {
        check_device_id(id)?;
        if !seen.insert(id) {
            return Err(DxlError::InvalidRequest);
        }
    }
    if ids.is_empty() { Err(DxlError::InvalidRequest) } else { Ok(()) }
}

/// Writes one packet, stuffing as it goes.
struct Encoder<'a> {
    buf: &'a mut [u8],
    len: usize,
    /// How many `FF` the body ends in, counted up to 2.
    run: u8,
}

impl<'a> Encoder<'a> {
    fn new(buf: &'a mut [u8], id: u8, instruction: u8) -> Result<Self, DxlError> {
        let mut packet = Self { buf, len: 0, run: 0 };
        for byte in HEADER {
            packet.push(byte)?;
        }
        packet.push(id)?;
        packet.push(0)?;
        packet.push(0)?;
        packet.body(&[instruction])?;
        Ok(packet)
    }

    fn push(&mut self, byte: u8) -> Result<(), DxlError> {
        *self.buf.get_mut(self.len).ok_or(DxlError::BufferTooSmall)? = byte;
        self.len += 1;
        Ok(())
    }

    fn body(&mut self, bytes: &[u8]) -> Result<(), DxlError> {
        for &byte in bytes {
            self.push(byte)?;
            self.run = match byte {
                0xff => (self.run + 1).min(2),
                0xfd if self.run == 2 => {
                    self.push(0xfd)?;
                    0
                }
                _ => 0,
            };
        }
        Ok(())
    }

    fn size(&mut self, size: usize) -> Result<(), DxlError> {
        let size = u16::try_from(size).map_err(|_| DxlError::BufferTooSmall)?;
        self.body(&size.to_le_bytes())
    }

    fn finish(mut self) -> Result<usize, DxlError> {
        let length = u16::try_from(self.len - PREFIX + CRC_LEN).map_err(|_| DxlError::BufferTooSmall)?;
        self.buf[5..PREFIX].copy_from_slice(&length.to_le_bytes());
        let crc = crc16(0, &self.buf[..self.len]).to_le_bytes();
        self.push(crc[0])?;
        self.push(crc[1])?;
        Ok(self.len)
    }
}

/// The one instruction that may go to `BROADCAST`: it changes nothing.
pub fn encode_ping(buf: &mut [u8], id: u8) -> Result<usize, DxlError> {
    if id != BROADCAST {
        check_device_id(id)?;
    }
    Encoder::new(buf, id, PING)?.finish()
}

pub fn encode_read(buf: &mut [u8], id: u8, addr: u16, size: usize) -> Result<usize, DxlError> {
    check_device_id(id)?;
    let mut packet = Encoder::new(buf, id, READ)?;
    packet.body(&addr.to_le_bytes())?;
    packet.size(size)?;
    packet.finish()
}

pub fn encode_write(buf: &mut [u8], id: u8, addr: u16, data: &[u8]) -> Result<usize, DxlError> {
    check_device_id(id)?;
    let mut packet = Encoder::new(buf, id, WRITE)?;
    packet.body(&addr.to_le_bytes())?;
    packet.body(data)?;
    packet.finish()
}

pub fn encode_reboot(buf: &mut [u8], id: u8) -> Result<usize, DxlError> {
    check_device_id(id)?;
    Encoder::new(buf, id, REBOOT)?.finish()
}

pub fn encode_sync_read(buf: &mut [u8], kind: SyncReadKind, addr: u16, size: usize, ids: &[u8]) -> Result<usize, DxlError> {
    check_id_list(ids)?;
    let instruction = match kind {
        SyncReadKind::Separate => SYNC_READ,
        SyncReadKind::Fast => FAST_SYNC_READ,
    };
    let mut packet = Encoder::new(buf, BROADCAST, instruction)?;
    packet.body(&addr.to_le_bytes())?;
    packet.size(size)?;
    packet.body(ids)?;
    packet.finish()
}

/// `data` holds `size` bytes for each ID, in the order of `ids`.
pub fn encode_sync_write(buf: &mut [u8], _proof: SyncWriteAllowed, addr: u16, size: usize, ids: &[u8], data: &[u8]) -> Result<usize, DxlError> {
    check_id_list(ids)?;
    if size == 0 || ids.len().checked_mul(size) != Some(data.len()) {
        return Err(DxlError::InvalidRequest);
    }
    let mut packet = Encoder::new(buf, BROADCAST, SYNC_WRITE)?;
    packet.body(&addr.to_le_bytes())?;
    packet.size(size)?;
    for (&id, item) in ids.iter().zip(data.chunks_exact(size)) {
        packet.body(&[id])?;
        packet.body(item)?;
    }
    packet.finish()
}

/// The largest status packet that can carry `size` data bytes, stuffing included.
pub(crate) fn max_status_packet(size: usize) -> usize {
    let body = size.saturating_add(2);
    (PREFIX + CRC_LEN).saturating_add(body).saturating_add(body / 3)
}

/// Where an intact, unstuffed packet lies in the buffer it was found in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Frame {
    pub id: u8,
    pub instruction: u8,
    params: usize,
    params_end: usize,
    /// The first byte after the packet as received.
    pub next: usize,
}

impl Frame {
    pub fn params<'a>(&self, buf: &'a [u8]) -> &'a [u8] {
        &buf[self.params..self.params_end]
    }

    /// The error byte and the data, if this is a status packet.
    pub fn item<'a>(&self, buf: &'a [u8]) -> Option<Item<'a>> {
        match self.params(buf) {
            [error, data @ ..] if self.instruction == STATUS => Some(Item { id: self.id, status: Status(*error), data }),
            _ => None,
        }
    }
}

pub(crate) enum Scan {
    Frame(Frame),
    /// No packet yet. One may begin at this offset, so nothing before it is needed again.
    Incomplete(usize),
}

/// Finds the first intact packet at or after `from` and unstuffs it in place.
///
/// The CRC is checked over the bytes as received, before unstuffing. After a failure the search
/// goes on one byte later: the claimed length of a damaged packet means nothing.
pub(crate) fn scan(buf: &mut [u8], from: usize, max_packet: usize, crc_failed: &mut bool) -> Scan {
    let mut at = from;
    while at < buf.len() {
        let rest = &buf[at..];
        let seen = rest.len().min(HEADER.len());
        if rest[..seen] != HEADER[..seen] {
            at += 1;
            continue;
        }
        if rest.len() < PREFIX {
            return Scan::Incomplete(at);
        }
        let id = rest[4];
        let length = usize::from(u16::from_le_bytes([rest[5], rest[6]]));
        let total = PREFIX + length;
        if (id > MAX_ID && id != BROADCAST) || length < 1 + CRC_LEN || total > max_packet {
            at += 1;
            continue;
        }
        if rest.len() < total {
            return Scan::Incomplete(at);
        }
        let crc_at = total - CRC_LEN;
        if crc16(0, &rest[..crc_at]).to_le_bytes() != rest[crc_at..total] {
            *crc_failed = true;
            at += 1;
            continue;
        }
        let instruction = rest[PREFIX];
        let params = at + PREFIX + 1;
        let params_end = params + unstuff(&mut buf[params..at + crc_at]);
        return Scan::Frame(Frame { id, instruction, params, params_end, next: at + total });
    }
    Scan::Incomplete(at)
}

/// As `scan`, when no more bytes will come: an unfinished packet may hide an intact one.
pub(crate) fn scan_rest(buf: &mut [u8], mut from: usize, max_packet: usize, crc_failed: &mut bool) -> Option<Frame> {
    while from < buf.len() {
        match scan(buf, from, max_packet, crc_failed) {
            Scan::Frame(frame) => return Some(frame),
            Scan::Incomplete(at) => from = at + 1,
        }
    }
    None
}

/// Removes the `FD` after each `FF FF FD`. Returns the new length.
fn unstuff(body: &mut [u8]) -> usize {
    let (mut read, mut write) = (0, 0);
    while read < body.len() {
        body[write] = body[read];
        read += 1;
        write += 1;
        if body[..write].ends_with(&HEADER[..3]) && body.get(read) == Some(&0xfd) {
            // The dropped byte ends the pattern, so the next one starts afresh.
            read += 1;
        }
    }
    write
}

/// A decoded packet of any kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet<'a> {
    pub id: u8,
    pub instruction: u8,
    pub params: &'a [u8],
}

/// Decodes the first intact packet in `buf`, which is unstuffed in place.
///
/// Not for the joined reply to a Fast Sync Read, which is never stuffed: see [`crate::fast_sync`].
pub fn decode(buf: &mut [u8]) -> Result<Packet<'_>, DxlError> {
    let mut crc_failed = false;
    let max_packet = buf.len();
    match scan_rest(buf, 0, max_packet, &mut crc_failed) {
        Some(frame) => Ok(Packet { id: frame.id, instruction: frame.instruction, params: frame.params(buf) }),
        None if crc_failed => Err(DxlError::CrcMismatch),
        None => Err(DxlError::Timeout),
    }
}
