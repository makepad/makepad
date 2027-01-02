//! A `DuckLinkV2` message that is longer than a datagram, a picture, in numbered parts.
//!
//! A part is `D F`, version 1, a zero, then as little-endian `u32`s the message's number, its whole
//! length and this part's place in it, then the bytes. Parts go out in order. A picture that misses
//! one is dropped whole: a new one is worth more than a late one.

use crate::DATAGRAM;
use duck_ctl::wire;

pub const HEADER: usize = 16;
/// The bytes of a full part.
pub const PART: usize = DATAGRAM - HEADER;
/// The longest message there is.
pub const LONGEST: usize = wire::HEADER + wire::MAX_PAYLOAD;
const MAGIC: [u8; 4] = [b'D', b'F', 1, 0];

/// Writes one part's header.
pub fn put_header(out: &mut [u8; HEADER], id: u32, total: u32, at: u32) {
    for (place, word) in out.as_chunks_mut::<4>().0.iter_mut().zip([MAGIC, id.to_le_bytes(), total.to_le_bytes(), at.to_le_bytes()]) {
        *place = word;
    }
}

/// The receiving side, over a buffer that holds the longest message it is to take. Numbers only go up,
/// so a sender that started over needs a new one.
pub struct Reassembler<'a> {
    buffer: &'a mut [u8],
    /// The message under way: its number, length and how much of it is here.
    current: Option<(u32, usize, usize)>,
    /// The newest message that began, complete or not.
    newest: Option<u32>,
}

impl<'a> Reassembler<'a> {
    pub fn new(buffer: &'a mut [u8]) -> Self {
        Self { buffer, current: None, newest: None }
    }

    /// Whether a datagram is a part, and no message of its own.
    pub fn is_part(datagram: &[u8]) -> bool {
        datagram.starts_with(&MAGIC)
    }

    /// Takes a part, and returns the message that it completes.
    pub fn push(&mut self, datagram: &[u8]) -> Option<&[u8]> {
        let (header, bytes) = datagram.split_first_chunk::<HEADER>()?;
        let [magic, id, total, at] = *header.as_chunks::<4>().0 else { return None };
        let (id, total, at) = (u32::from_le_bytes(id), u32::from_le_bytes(total) as usize, u32::from_le_bytes(at) as usize);
        // A part says something, so its message is not empty either.
        if magic != MAGIC || bytes.is_empty() || total < bytes.len() {
            return None;
        }
        // The numbers wrap. A late first part must neither end a newer message nor follow one.
        let is_late = self.newest.is_some_and(|newest| (id.wrapping_sub(newest) as i32) < 0);
        if at == 0 && total <= LONGEST.min(self.buffer.len()) && !is_late {
            (self.current, self.newest) = (Some((id, total, 0)), Some(id));
        }
        if self.current != Some((id, total, at)) {
            // One of an older message changes nothing.
            self.current = self.current.filter(|(current, ..)| *current != id);
            return None;
        }
        let Some(end) = at.checked_add(bytes.len()).filter(|end| *end <= total) else {
            self.current = None;
            return None;
        };
        self.buffer[at..end].copy_from_slice(bytes);
        self.current = (end < total).then_some((id, total, end));
        (end == total).then(|| &self.buffer[..total])
    }
}
