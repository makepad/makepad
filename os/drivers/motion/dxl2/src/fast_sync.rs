//! The joined reply to a Fast Sync Read (0x8a).
//!
//! `FF FF FD 00 | FE | Length (2) | 55`, then for each requested device, in request order,
//! `error | ID | data | CRC (2)`. Length is `1 + devices * (size + 4)`.
//!
//! - The reply is **not byte-stuffed**. `FF FF FD` in the data is data.
//! - Every CRC is one running CRC: it covers all bytes from the header to the end of that
//!   device's data, **including the CRC bytes of the devices before it**. The manual does not
//!   say so in words; the CRCs of its printed example fit this rule and no other, see the tests.
//!
//! So one damaged byte spoils its own block and all later ones, and each block before it is
//! proven good. The reader yields those blocks, then one error.

use crate::crc::crc16;
use crate::packet::{Item, Status, BROADCAST, HEADER, STATUS};
use crate::DxlError;

pub(crate) const PREAMBLE: usize = 8;
/// Error, ID and CRC of one block.
const BLOCK_OVERHEAD: usize = 4;

/// The start of the one reply that fits the request, or `None` if its length field overflows.
pub(crate) fn preamble(devices: usize, size: usize) -> Option<[u8; PREAMBLE]> {
    let blocks = devices.checked_mul(size.checked_add(BLOCK_OVERHEAD)?)?;
    let [low, high] = u16::try_from(blocks.checked_add(1)?).ok()?.to_le_bytes();
    let [h1, h2, h3, reserved] = HEADER;
    Some([h1, h2, h3, reserved, BROADCAST, low, high, STATUS])
}

pub(crate) fn block_len(size: usize) -> usize {
    size + BLOCK_OVERHEAD
}

/// Yields one item per device, as long as they check out.
#[derive(Clone, Debug)]
pub struct Blocks<'a> {
    rest: &'a [u8],
    ids: &'a [u8],
    size: usize,
    crc: u16,
}

/// Reads a joined reply that starts at `reply[0]`. It may be cut short: the blocks that arrived
/// whole are still good. Positions and length come from the request, never from the data.
pub fn blocks<'a>(reply: &'a [u8], ids: &'a [u8], size: usize) -> Result<Blocks<'a>, DxlError> {
    let expected = preamble(ids.len(), size).ok_or(DxlError::BufferTooSmall)?;
    let Some(rest) = reply.strip_prefix(&expected) else {
        return Err(if reply.len() < PREAMBLE { DxlError::Timeout } else { DxlError::UnexpectedReply });
    };
    Ok(Blocks { rest, ids, size, crc: crc16(0, &expected) })
}

impl<'a> Iterator for Blocks<'a> {
    type Item = Result<Item<'a>, DxlError>;

    fn next(&mut self) -> Option<Self::Item> {
        let (&id, later) = self.ids.split_first()?;
        let result = self.block(id);
        self.ids = if result.is_ok() { later } else { &[] };
        Some(result)
    }
}

impl<'a> Blocks<'a> {
    fn block(&mut self, id: u8) -> Result<Item<'a>, DxlError> {
        if self.rest.len() < block_len(self.size) {
            return Err(DxlError::Timeout);
        }
        let (block, rest) = self.rest.split_at(block_len(self.size));
        let (body, crc) = block.split_at(self.size + 2);
        self.crc = crc16(self.crc, body);
        if self.crc.to_le_bytes() != crc {
            return Err(DxlError::CrcMismatch);
        }
        if body[1] != id {
            return Err(DxlError::UnexpectedReply);
        }
        self.crc = crc16(self.crc, crc);
        self.rest = rest;
        Ok(Item { id, status: Status(body[0]), data: &body[2..] })
    }
}
