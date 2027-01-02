//! A kernel image for an RK3566 board's slot A, over UDP: the image check and the receiver.
//!
//! Each datagram is one packet, all numbers little-endian:
//!
//! ```text
//!   0   "MOTA"   4  version 1   5  kind   6  session id (u32)
//!
//!   1 Begin    10 image bytes (u32)   14 chunk bytes (u16)   16 SHA-256 of the image
//!   2 Chunk    10 index (u16)         12 data: a whole chunk, the last one what is left
//!   3 Commit
//!   4 Abort
//!   0x81 Ack     10 chunks received (u16)   12 chunks in all (u16)   14 first one missing (u16)
//!   0x82 Ready   the image is whole and verified
//!   0x83 Reject  10 `OtaReject`
//! ```
//!
//! Every request may be lost, repeated or late: sent again, it gets the same answer. A sender sends
//! from the first missing chunk on until none is missing, then commits.
//!
//! The digest proves that the image is the one `Begin` announced, **not who sent it**. Whoever
//! passes datagrams to an `OtaReceiver` first has to establish that the sender may replace the kernel.
//!
//! Any other file can come the same way: with another magic in the requests, for [`OtaPacket::parse_as`], and to a
//! receiver [for a file](OtaReceiver::for_file). The replies are the same.
#![forbid(unsafe_code)]

use crate::arm64::{ImageHeader, IMAGE_HEADER_LEN};
use crate::ota::Sha256;

// --- The image -----------------------------------------------------------------------------------

/// Where the loader puts the image, and the device tree above it.
pub const KERNEL_ADDR_R: u64 = 0x0028_0000;
pub const FDT_ADDR_R: u64 = 0x0830_0000;
/// The image with its BSS has to end below the device tree.
pub const MAX_IMAGE_SIZE: u64 = FDT_ADDR_R - KERNEL_ADDR_R;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageError {
    /// Shorter than its header.
    TooShort,
    /// Longer than the slot has room for.
    TooLong,
    BadMagic,
    /// The first instruction is not a branch past the header to code in the file.
    NoEntry,
    /// `text_offset` does not match [`KERNEL_ADDR_R`].
    BadTextOffset,
    /// `image_size` is 0, or reaches into the device tree.
    BadImageSize,
    /// The file is longer than the `image_size` in its header.
    LongerThanDeclared,
    BadDigest,
}

/// The header of an arm64 `Image` that an RK3566 board's loader can start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arm64ImageHeader(pub ImageHeader);

impl Arm64ImageHeader {
    pub fn parse(image: &[u8], max_slot_bytes: usize) -> Result<Self, ImageError> {
        if image.len() < IMAGE_HEADER_LEN { return Err(ImageError::TooShort); }
        if image.len() > max_slot_bytes { return Err(ImageError::TooLong); }
        let header = ImageHeader::parse(image).map_err(|_| ImageError::BadMagic)?;
        if header.text_offset != KERNEL_ADDR_R { return Err(ImageError::BadTextOffset); }
        if header.image_size == 0 || header.image_size > MAX_IMAGE_SIZE { return Err(ImageError::BadImageSize); }
        if image.len() as u64 > header.image_size { return Err(ImageError::LongerThanDeclared); }
        if image.len() < IMAGE_HEADER_LEN + 4 { return Err(ImageError::NoEntry); }
        let code = IMAGE_HEADER_LEN as i64..=(image.len() as i64 - 4);
        if !header.code0_is_branch() || !code.contains(&header.branch_target()) { return Err(ImageError::NoEntry); }
        Ok(Self(header))
    }

    /// `parse`, and the digest of the whole file. Also for what is read back from the slot.
    pub fn verify(image: &[u8], max_slot_bytes: usize, sha256: &[u8; 32]) -> Result<Self, ImageError> {
        let header = Self::parse(image, max_slot_bytes)?;
        if Sha256::digest(image) != *sha256 { return Err(ImageError::BadDigest); }
        Ok(header)
    }
}

// --- Packets -------------------------------------------------------------------------------------

pub const MAGIC: [u8; 4] = *b"MOTA";
pub const VERSION: u8 = 1;
pub const MAX_CHUNK_BYTES: usize = 1024;
pub const MAX_CHUNKS: usize = 4096;
pub const MAX_TRANSFER_BYTES: usize = MAX_CHUNKS * MAX_CHUNK_BYTES;

const PREFIX_LEN: usize = 10;
const CHUNK_DATA_AT: usize = 12;
pub const MAX_PACKET_BYTES: usize = CHUNK_DATA_AT + MAX_CHUNK_BYTES;
pub const MAX_REPLY_BYTES: usize = 16;

const BEGIN: u8 = 1;
const CHUNK: u8 = 2;
const COMMIT: u8 = 3;
const ABORT: u8 = 4;
const ACK: u8 = 0x81;
const READY: u8 = 0x82;
const REJECT: u8 = 0x83;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtaPacket<'a> {
    Begin { session_id: u32, total_bytes: u32, chunk_size: u16, sha256: [u8; 32] },
    Chunk { session_id: u32, index: u16, data: &'a [u8] },
    Commit { session_id: u32 },
    Abort { session_id: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum OtaReject {
    /// Another transfer is open, or this one began with other terms.
    Busy = 1,
    /// No transfer with this id is open.
    NoSession = 2,
    /// The image or chunk size announced is not possible here.
    BadSize = 3,
    /// No such chunk, or not of its length.
    BadChunk = 4,
    /// All of it came, and it is not an image this board can start.
    BadImage = 5,
    /// All of it came, and it is not what `Begin` announced.
    BadDigest = 6,
    Aborted = 7,
    /// It was whole, and the slot did not take it.
    NotInstalled = 8,
}

impl OtaReject {
    const fn from_u8(code: u8) -> Option<Self> {
        Some(match code {
            1 => Self::Busy,
            2 => Self::NoSession,
            3 => Self::BadSize,
            4 => Self::BadChunk,
            5 => Self::BadImage,
            6 => Self::BadDigest,
            7 => Self::Aborted,
            8 => Self::NotInstalled,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtaReply {
    /// `next_missing` is `total_chunks` when none is.
    Ack { session_id: u32, received_chunks: u16, total_chunks: u16, next_missing: u16 },
    Ready { session_id: u32 },
    Reject { session_id: u32, code: OtaReject },
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> { Some(u16::from_le_bytes(*b.get(at..)?.first_chunk()?)) }
fn u32_at(b: &[u8], at: usize) -> Option<u32> { Some(u32::from_le_bytes(*b.get(at..)?.first_chunk()?)) }

/// The kind and session id of a packet of this protocol and version.
fn prefix(b: &[u8], magic: &[u8; 4]) -> Option<(u8, u32)> {
    if b.get(..4)? != magic || *b.get(4)? != VERSION { return None; }
    Some((*b.get(5)?, u32_at(b, 6)?))
}

/// Writes the prefix and `fields` to `out`, and returns the length.
fn write(out: &mut [u8], kind: u8, session_id: u32, fields: &[&[u8]]) -> Option<usize> {
    let mut len = 0;
    let session = session_id.to_le_bytes();
    for part in [&MAGIC[..], &[VERSION, kind], &session].into_iter().chain(fields.iter().copied()) {
        out.get_mut(len..len + part.len())?.copy_from_slice(part);
        len += part.len();
    }
    Some(len)
}

impl<'a> OtaPacket<'a> {
    pub const fn session_id(&self) -> u32 {
        match *self {
            Self::Begin { session_id, .. } | Self::Chunk { session_id, .. } | Self::Commit { session_id } | Self::Abort { session_id } => session_id,
        }
    }

    /// `None` for anything but exactly one well-formed packet.
    pub fn parse(b: &'a [u8]) -> Option<Self> { Self::parse_as(&MAGIC, b) }

    /// `parse` for packets that begin with `magic` and are the same otherwise.
    pub fn parse_as(magic: &[u8; 4], b: &'a [u8]) -> Option<Self> {
        let (kind, session_id) = prefix(b, magic)?;
        Some(match (kind, b.len()) {
            (BEGIN, 48) => Self::Begin { session_id, total_bytes: u32_at(b, 10)?, chunk_size: u16_at(b, 14)?, sha256: *b[16..].first_chunk()? },
            (CHUNK, 13..=MAX_PACKET_BYTES) => Self::Chunk { session_id, index: u16_at(b, 10)?, data: &b[CHUNK_DATA_AT..] },
            (COMMIT, PREFIX_LEN) => Self::Commit { session_id },
            (ABORT, PREFIX_LEN) => Self::Abort { session_id },
            _ => return None,
        })
    }

    /// The length written, `None` when `out` is too small. `MAX_PACKET_BYTES` are always enough.
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        match *self {
            Self::Begin { session_id, total_bytes, chunk_size, ref sha256 } =>
                write(out, BEGIN, session_id, &[&total_bytes.to_le_bytes(), &chunk_size.to_le_bytes(), sha256]),
            Self::Chunk { session_id, index, data } => {
                if !(1..=MAX_CHUNK_BYTES).contains(&data.len()) { return None; }
                write(out, CHUNK, session_id, &[&index.to_le_bytes(), data])
            }
            Self::Commit { session_id } => write(out, COMMIT, session_id, &[]),
            Self::Abort { session_id } => write(out, ABORT, session_id, &[]),
        }
    }
}

impl OtaReply {
    pub fn parse(b: &[u8]) -> Option<Self> {
        let (kind, session_id) = prefix(b, &MAGIC)?;
        Some(match (kind, b.len()) {
            (ACK, 16) => Self::Ack { session_id, received_chunks: u16_at(b, 10)?, total_chunks: u16_at(b, 12)?, next_missing: u16_at(b, 14)? },
            (READY, PREFIX_LEN) => Self::Ready { session_id },
            (REJECT, 11) => Self::Reject { session_id, code: OtaReject::from_u8(b[10])? },
            _ => return None,
        })
    }

    /// The length written, `None` when `out` is too small. `MAX_REPLY_BYTES` are always enough.
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        match *self {
            Self::Ack { session_id, received_chunks, total_chunks, next_missing } =>
                write(out, ACK, session_id, &[&received_chunks.to_le_bytes(), &total_chunks.to_le_bytes(), &next_missing.to_le_bytes()]),
            Self::Ready { session_id } => write(out, READY, session_id, &[]),
            Self::Reject { session_id, code } => write(out, REJECT, session_id, &[&[code as u8]]),
        }
    }
}

// --- The receiver --------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtaState {
    Idle,
    Receiving,
    /// The image is in the staging buffer, whole, and can start on this board.
    Verified { len: usize, sha256: [u8; 32] },
    /// The transfer ended without an image. A new one may begin.
    Failed(OtaReject),
}

/// The terms of a transfer, as `Begin` gave them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Transfer {
    session_id: u32,
    total_bytes: usize,
    chunk_size: usize,
    sha256: [u8; 32],
}

impl Transfer {
    const NONE: Self = Self { session_id: 0, total_bytes: 0, chunk_size: 1, sha256: [0; 32] };

    const fn chunks(&self) -> usize { self.total_bytes.div_ceil(self.chunk_size) }
}

/// Collects one image at a time in a buffer of the caller's, lent or given.
///
/// An open transfer is not displaced by a `Begin` for another, which may be a late datagram. The
/// receiver has no clock: call `reset` when a transfer has been silent for too long, and once a
/// verified image is installed.
///
/// A chunk costs one copy. `Commit` hashes the whole image before it returns.
pub struct OtaReceiver<S> {
    staging: S,
    max_slot_bytes: usize,
    /// It has to be an image that this board can start.
    is_image: bool,
    state: OtaState,
    transfer: Transfer,
    /// Bit n: chunk n is in `staging`.
    received: [u64; MAX_CHUNKS / 64],
    received_chunks: u16,
    /// Every chunk before this one is there.
    next_missing: u16,
}

const _: () = assert!(size_of::<OtaReceiver<&mut [u8]>>() <= 704 && !core::mem::needs_drop::<OtaReceiver<&mut [u8]>>());
const _: () = assert!(!core::mem::needs_drop::<OtaPacket>() && size_of::<OtaReply>() <= 12);

impl<S: AsRef<[u8]> + AsMut<[u8]>> OtaReceiver<S> {
    /// `max_slot_bytes`: what the file in the slot has room for. `staging` may be smaller or larger.
    pub const fn new(staging: S, max_slot_bytes: usize) -> Self {
        Self { staging, max_slot_bytes, is_image: true, state: OtaState::Idle, transfer: Transfer::NONE, received: [0; MAX_CHUNKS / 64], received_chunks: 0, next_missing: 0 }
    }

    /// For any file of at least [`IMAGE_HEADER_LEN`] bytes: only its digest is checked.
    pub fn for_file(staging: S, max_bytes: usize) -> Self { Self { is_image: false, ..Self::new(staging, max_bytes) } }

    pub const fn state(&self) -> OtaState { self.state }

    /// The transfer that `state` speaks of, unless that is `Idle`.
    pub const fn session_id(&self) -> u32 { self.transfer.session_id }

    /// The image, once it is verified.
    pub fn verified_image(&self) -> Option<&[u8]> {
        match self.state {
            OtaState::Verified { len, .. } => self.staging.as_ref().get(..len),
            _ => None,
        }
    }

    /// The staging buffer with the file at its front, once that is verified.
    pub fn into_verified(self) -> Option<S> { matches!(self.state, OtaState::Verified { .. }).then_some(self.staging) }

    /// Forgets the transfer, whatever its state.
    pub fn reset(&mut self) { self.state = OtaState::Idle; }

    /// The answer to a datagram, `None` for one that is not a packet of this protocol.
    pub fn on_datagram(&mut self, datagram: &[u8]) -> Option<OtaReply> {
        Some(self.handle(OtaPacket::parse(datagram)?))
    }

    pub fn handle(&mut self, packet: OtaPacket) -> OtaReply {
        let (session_id, answer) = match packet {
            OtaPacket::Begin { session_id, total_bytes, chunk_size, sha256 } =>
                (session_id, self.begin(Transfer { session_id, total_bytes: total_bytes as usize, chunk_size: chunk_size.into(), sha256 })),
            OtaPacket::Chunk { session_id, index, data } => (session_id, self.open(session_id).and_then(|()| self.chunk(index, data))),
            OtaPacket::Commit { session_id } => (session_id, self.open(session_id).and_then(|()| self.commit())),
            OtaPacket::Abort { session_id } => (session_id, self.open(session_id).and_then(|()| Err(self.fail(OtaReject::Aborted)))),
        };
        answer.unwrap_or_else(|code| OtaReply::Reject { session_id, code })
    }

    /// Whether `session_id` is open. A failed transfer answers with the reason it failed for.
    fn open(&self, session_id: u32) -> Result<(), OtaReject> {
        match self.state {
            OtaState::Idle => Err(OtaReject::NoSession),
            _ if session_id != self.transfer.session_id => Err(OtaReject::NoSession),
            OtaState::Failed(code) => Err(code),
            OtaState::Receiving | OtaState::Verified { .. } => Ok(()),
        }
    }

    fn fail(&mut self, code: OtaReject) -> OtaReject {
        self.state = OtaState::Failed(code);
        code
    }

    /// How far the transfer is.
    pub fn ack(&self) -> OtaReply {
        // (`begin` bounds the count by MAX_CHUNKS)
        OtaReply::Ack { session_id: self.transfer.session_id, received_chunks: self.received_chunks,
            total_chunks: self.transfer.chunks() as u16, next_missing: self.next_missing }
    }

    fn begin(&mut self, transfer: Transfer) -> Result<OtaReply, OtaReject> {
        match self.state {
            OtaState::Receiving | OtaState::Verified { .. } => {
                return if transfer == self.transfer { Ok(self.ack()) } else { Err(OtaReject::Busy) };
            }
            OtaState::Failed(code) if transfer.session_id == self.transfer.session_id => return Err(code),
            OtaState::Idle | OtaState::Failed(_) => {}
        }
        let room = self.staging.as_ref().len().min(self.max_slot_bytes);
        if !(1..=MAX_CHUNK_BYTES).contains(&transfer.chunk_size)
            || !(IMAGE_HEADER_LEN..=room).contains(&transfer.total_bytes)
            || transfer.chunks() > MAX_CHUNKS { return Err(OtaReject::BadSize); }
        self.transfer = transfer;
        self.received = [0; MAX_CHUNKS / 64];
        self.received_chunks = 0;
        self.next_missing = 0;
        self.state = OtaState::Receiving;
        Ok(self.ack())
    }

    fn has(&self, index: u16) -> bool { self.received[usize::from(index) / 64] >> (index % 64) & 1 != 0 }

    fn chunk(&mut self, index: u16, data: &[u8]) -> Result<OtaReply, OtaReject> {
        let total = self.transfer.chunks();
        if usize::from(index) >= total { return Err(OtaReject::BadChunk); }
        let start = usize::from(index) * self.transfer.chunk_size;
        let end = (start + self.transfer.chunk_size).min(self.transfer.total_bytes);
        if data.len() != end - start { return Err(OtaReject::BadChunk); }
        // The first copy stays. A verified image has every chunk, so nothing changes it any more.
        if !self.has(index) {
            self.staging.as_mut()[start..end].copy_from_slice(data);
            self.received[usize::from(index) / 64] |= 1 << (index % 64);
            self.received_chunks += 1;
            while usize::from(self.next_missing) < total && self.has(self.next_missing) { self.next_missing += 1; }
        }
        Ok(self.ack())
    }

    fn commit(&mut self) -> Result<OtaReply, OtaReject> {
        let Transfer { session_id, total_bytes: len, sha256, .. } = self.transfer;
        if self.state == OtaState::Receiving {
            if usize::from(self.received_chunks) != self.transfer.chunks() { return Ok(self.ack()); }
            let file = &self.staging.as_ref()[..len];
            if self.is_image && Arm64ImageHeader::parse(file, self.max_slot_bytes).is_err() { return Err(self.fail(OtaReject::BadImage)); }
            if Sha256::digest(file) != sha256 { return Err(self.fail(OtaReject::BadDigest)); }
            self.state = OtaState::Verified { len, sha256 };
        }
        Ok(OtaReply::Ready { session_id })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arm64::{branch_to, IMAGE_FLAGS_4K_ANYWHERE, IMAGE_MAGIC_OFFSET};
    use std::{vec, vec::Vec};

    const SLOT: usize = 2 << 20;
    const ID: u32 = 0x1234_5678;

    fn image(len: usize) -> Vec<u8> {
        let mut image: Vec<u8> = (0..len as u32).map(|i| (i.wrapping_mul(0x9e37_79b1) >> 24) as u8).collect();
        let header = ImageHeader { code0: branch_to(64), text_offset: KERNEL_ADDR_R, image_size: len as u64 + 0x8000, flags: IMAGE_FLAGS_4K_ANYWHERE };
        image[..IMAGE_HEADER_LEN].copy_from_slice(&header.encode());
        image
    }

    fn begin(image: &[u8], chunk_size: u16) -> OtaPacket<'static> {
        OtaPacket::Begin { session_id: ID, total_bytes: image.len() as u32, chunk_size, sha256: Sha256::digest(image) }
    }

    fn chunk(image: &[u8], size: usize, index: u16) -> OtaPacket<'_> {
        let start = usize::from(index) * size;
        OtaPacket::Chunk { session_id: ID, index, data: &image[start..image.len().min(start + size)] }
    }

    const fn ack(received_chunks: u16, total_chunks: u16, next_missing: u16) -> OtaReply {
        OtaReply::Ack { session_id: ID, received_chunks, total_chunks, next_missing }
    }

    const fn reject(code: OtaReject) -> OtaReply { OtaReply::Reject { session_id: ID, code } }

    /// A whole transfer of `image` in order, announced as `terms`, up to the answer to `Commit`.
    fn transfer(rx: &mut OtaReceiver<impl AsRef<[u8]> + AsMut<[u8]>>, terms: OtaPacket, image: &[u8]) -> OtaReply {
        let total = image.len().div_ceil(1024) as u16;
        assert_eq!(rx.handle(terms), ack(0, total, 0));
        for i in 0..total { assert_eq!(rx.handle(chunk(image, 1024, i)), ack(i + 1, total, i + 1)); }
        rx.handle(OtaPacket::Commit { session_id: ID })
    }

    #[test]
    fn rk3566_ota_checks_the_image_header() {
        let good = image(4096);
        let header = Arm64ImageHeader::verify(&good, 4096, &Sha256::digest(&good)).unwrap().0;
        assert_eq!((header.code0, header.text_offset, header.image_size, header.flags), (0x1400_0010, 0x28_0000, 4096 + 0x8000, 0xA));
        assert_eq!(MAX_IMAGE_SIZE, 0x0808_0000);
        assert_eq!(good[0x38..0x3c], 0x644d_5241u32.to_le_bytes());
        assert_eq!(Arm64ImageHeader::verify(&good, 4096, &[0; 32]), Err(ImageError::BadDigest));
        assert_eq!(Arm64ImageHeader::parse(&good[..63], 4096), Err(ImageError::TooShort));
        assert_eq!(Arm64ImageHeader::parse(&good, 4095), Err(ImageError::TooLong));
        assert_eq!(Arm64ImageHeader::parse(&[0; 4096], 4096), Err(ImageError::BadMagic));
        for (at, bytes, result) in [
            (IMAGE_MAGIC_OFFSET, &b"ARM\x65"[..], Err(ImageError::BadMagic)),
            (0, &[0; 4], Err(ImageError::NoEntry)),
            (0, &0xd503_201fu32.to_le_bytes(), Err(ImageError::NoEntry)),
            (0, &branch_to(60).to_le_bytes(), Err(ImageError::NoEntry)),
            (0, &branch_to(-4).to_le_bytes(), Err(ImageError::NoEntry)),
            (0, &branch_to(4096).to_le_bytes(), Err(ImageError::NoEntry)),
            (0, &branch_to(4092).to_le_bytes(), Ok(())),
            (16, &0u64.to_le_bytes(), Err(ImageError::BadImageSize)),
            (16, &4095u64.to_le_bytes(), Err(ImageError::LongerThanDeclared)),
            (16, &4096u64.to_le_bytes(), Ok(())),
            (16, &MAX_IMAGE_SIZE.to_le_bytes(), Ok(())),
            (16, &(MAX_IMAGE_SIZE + 1).to_le_bytes(), Err(ImageError::BadImageSize)),
            (16, &u64::MAX.to_le_bytes(), Err(ImageError::BadImageSize)),
        ] {
            let mut image = good.clone();
            image[at..at + bytes.len()].copy_from_slice(bytes);
            assert_eq!(Arm64ImageHeader::parse(&image, 4096).map(drop), result, "{at} {bytes:x?}");
        }
    }

    #[test]
    fn rk3566_ota_packets_have_one_form() {
        let sha256 = core::array::from_fn(|i| i as u8);
        let data = [7; MAX_CHUNK_BYTES];
        let mut buf = [0; MAX_PACKET_BYTES];
        for (packet, len) in [
            (OtaPacket::Begin { session_id: ID, total_bytes: 0x0102_0304, chunk_size: 1024, sha256 }, 48),
            (OtaPacket::Chunk { session_id: ID, index: 0x0506, data: &data }, MAX_PACKET_BYTES),
            (OtaPacket::Chunk { session_id: ID, index: 1, data: &data[..1] }, 13),
            (OtaPacket::Commit { session_id: ID }, 10),
            (OtaPacket::Abort { session_id: ID }, 10),
        ] {
            assert_eq!(packet.encode(&mut buf), Some(len));
            assert_eq!(OtaPacket::parse(&buf[..len]), Some(packet));
            assert_eq!(packet.encode(&mut [0; MAX_PACKET_BYTES][..len - 1]), None);
            assert_eq!(OtaReply::parse(&buf[..len]), None);
            for other in [4, 5] {
                let mut bad = buf;
                bad[other] = 9;
                assert_eq!(OtaPacket::parse(&bad[..len]), None);
            }
        }
        OtaPacket::Begin { session_id: ID, total_bytes: 0x0102_0304, chunk_size: 1024, sha256 }.encode(&mut buf);
        assert_eq!(buf[..18], *b"MOTA\x01\x01\x78\x56\x34\x12\x04\x03\x02\x01\x00\x04\x00\x01");

        for (reply, len) in [(ack(1, 2, 3), 16), (OtaReply::Ready { session_id: ID }, 10)]
            .into_iter().chain((1..=8).map(|code| (reject(OtaReject::from_u8(code).unwrap()), 11))) {
            let mut buf = [0; MAX_REPLY_BYTES];
            assert_eq!(reply.encode(&mut buf), Some(len));
            assert_eq!(OtaReply::parse(&buf[..len]), Some(reply));
            assert!((0..len).all(|cut| OtaReply::parse(&buf[..cut]).is_none()));
        }
    }

    #[test]
    fn rk3566_ota_survives_loss_reordering_and_repeats() {
        let image = image(1_173_584);
        let total = image.len().div_ceil(1024) as u16;
        let mut staging = vec![0xee; SLOT];
        let mut rx = OtaReceiver::new(&mut staging, SLOT);
        let (mut buf, mut out) = ([0; MAX_PACKET_BYTES], [0; MAX_REPLY_BYTES]);
        // over the wire form both ways
        let mut send = |rx: &mut OtaReceiver<&mut Vec<u8>>, packet: OtaPacket| {
            let len = packet.encode(&mut buf).unwrap();
            let len = rx.on_datagram(&buf[..len]).unwrap().encode(&mut out).unwrap();
            OtaReply::parse(&out[..len]).unwrap()
        };
        let commit = OtaPacket::Commit { session_id: ID };
        assert_eq!(send(&mut rx, begin(&image, 1024)), ack(0, total, 0));
        // every chunk once in a scattered order, but each eleventh is lost
        let mut received = 0;
        for i in (0..7).flat_map(|first| (first..total).step_by(7)).rev().filter(|i| i % 11 != 0) {
            received += 1;
            for _ in 0..2 { assert_eq!(send(&mut rx, chunk(&image, 1024, i)), ack(received, total, 0)); }
        }
        // a repeated Begin resumes, an early Commit only reports
        assert_eq!(send(&mut rx, begin(&image, 1024)), ack(received, total, 0));
        assert_eq!(send(&mut rx, commit), ack(received, total, 0));
        assert_eq!((rx.state(), rx.verified_image()), (OtaState::Receiving, None));
        // the sender follows `next_missing`
        let mut missing = 0;
        while missing < total {
            received += 1;
            let next = (missing + 11).min(total);
            assert_eq!(send(&mut rx, chunk(&image, 1024, missing)), ack(received, total, next));
            missing = next;
        }
        for _ in 0..2 { assert_eq!(send(&mut rx, commit), OtaReply::Ready { session_id: ID }); }
        assert_eq!(rx.state(), OtaState::Verified { len: image.len(), sha256: Sha256::digest(&image) });

        // late datagrams cannot change a verified image, nor another transfer displace it
        assert_eq!(send(&mut rx, OtaPacket::Chunk { session_id: ID, index: 0, data: &[0; 1024] }), ack(total, total, total));
        assert_eq!(send(&mut rx, begin(&image[..4096], 1024)), reject(OtaReject::Busy));
        assert!(rx.verified_image() == Some(&image[..]));
        rx.reset();
        assert_eq!(rx.verified_image(), None);
        assert_eq!(send(&mut rx, commit), reject(OtaReject::NoSession));
        // nothing was written behind the image
        assert!(staging[image.len()..].iter().all(|&b| b == 0xee));
    }

    #[test]
    fn rk3566_ota_takes_a_file_that_is_no_image_only_where_it_may() {
        let file = vec![7; 5000];
        let mut staging = vec![0; 8192];
        assert_eq!(transfer(&mut OtaReceiver::new(&mut staging, 8192), begin(&file, 1024), &file), reject(OtaReject::BadImage));
        let mut rx = OtaReceiver::for_file(&mut staging, 8192);
        assert_eq!(transfer(&mut rx, begin(&file, 1024), &file), OtaReply::Ready { session_id: ID });
        assert!(rx.verified_image() == Some(&file[..]));
        let mut rx = OtaReceiver::for_file(&mut staging, 8192);
        assert_eq!(transfer(&mut rx, begin(&file, 1024), &[8; 5000]), reject(OtaReject::BadDigest));
        assert!(rx.into_verified().is_none());
        let mut rx = OtaReceiver::for_file(file.clone(), 8192);
        assert_eq!(transfer(&mut rx, begin(&file, 1024), &file), OtaReply::Ready { session_id: ID });
        assert_eq!(rx.ack(), OtaReply::Ack { session_id: ID, received_chunks: 5, total_chunks: 5, next_missing: 5 });
        assert!(rx.into_verified() == Some(file.clone()));
        assert_eq!(OtaReceiver::for_file(&mut staging, 4999).handle(begin(&file, 1024)), reject(OtaReject::BadSize));

        let mut buf = [0; MAX_PACKET_BYTES];
        let packet = OtaPacket::Commit { session_id: ID };
        let len = packet.encode(&mut buf).unwrap();
        buf[..4].copy_from_slice(b"ELSE");
        assert_eq!((OtaPacket::parse(&buf[..len]), OtaPacket::parse_as(b"ELSE", &buf[..len])), (None, Some(packet)));
    }

    #[test]
    fn rk3566_ota_refuses_a_bad_image_and_takes_the_next() {
        let good = image(5000);
        let mut staging = vec![0; 8192];
        let mut rx = OtaReceiver::new(&mut staging, 8192);
        let mut no_magic = good.clone();
        no_magic[IMAGE_MAGIC_OFFSET] = 0;
        let mut flipped = good.clone();
        flipped[4999] ^= 1;
        let begin_id = |session_id: u32, img: &[u8]| OtaPacket::Begin {
            session_id,
            total_bytes: img.len() as u32,
            chunk_size: 1024,
            sha256: Sha256::digest(img),
        };
        for (sid, sent, terms, code) in [
            (ID, &no_magic, begin_id(ID, &no_magic), OtaReject::BadImage),
            (ID + 1, &flipped, begin_id(ID + 1, &good), OtaReject::BadDigest),
        ] {
            let mut reply = rx.handle(terms);
            assert!(matches!(reply, OtaReply::Ack { .. }));
            for (i, part) in sent.chunks(1024).enumerate() {
                reply = rx.handle(OtaPacket::Chunk { session_id: sid, index: i as u16, data: part });
            }
            let _ = reply;
            assert_eq!(rx.handle(OtaPacket::Commit { session_id: sid }), OtaReply::Reject { session_id: sid, code });
            assert_eq!((rx.state(), rx.verified_image()), (OtaState::Failed(code), None));
            // the reason stays for a sender that missed it, including a delayed duplicate Begin
            assert_eq!(rx.handle(OtaPacket::Commit { session_id: sid }), OtaReply::Reject { session_id: sid, code });
            assert_eq!(rx.handle(terms), OtaReply::Reject { session_id: sid, code });
        }
        let sid_ok = ID + 2;
        assert!(matches!(rx.handle(begin_id(sid_ok, &good)), OtaReply::Ack { .. }));
        for (i, part) in good.chunks(1024).enumerate() {
            rx.handle(OtaPacket::Chunk { session_id: sid_ok, index: i as u16, data: part });
        }
        assert_eq!(rx.handle(OtaPacket::Commit { session_id: sid_ok }), OtaReply::Ready { session_id: sid_ok });
        assert!(rx.verified_image() == Some(&good[..]));
        for _ in 0..2 { assert_eq!(rx.handle(OtaPacket::Abort { session_id: sid_ok }), OtaReply::Reject { session_id: sid_ok, code: OtaReject::Aborted }); }
        assert_eq!(rx.handle(begin_id(sid_ok, &good)), OtaReply::Reject { session_id: sid_ok, code: OtaReject::Aborted });
        assert_eq!(rx.verified_image(), None);
        // A brand-new session id after Abort is accepted cleanly
        assert!(matches!(rx.handle(begin_id(ID + 3, &good)), OtaReply::Ack { .. }));
    }

    #[test]
    fn rk3566_ota_checks_text_offset_entry_instruction_and_chunk_encode_bounds() {
        let mut bad_offset = image(256);
        let h = ImageHeader { code0: branch_to(64), text_offset: 0x0010_0000, image_size: 4096, flags: IMAGE_FLAGS_4K_ANYWHERE };
        bad_offset[..IMAGE_HEADER_LEN].copy_from_slice(&h.encode());
        assert_eq!(Arm64ImageHeader::parse(&bad_offset, SLOT), Err(ImageError::BadTextOffset));

        // 66-byte image branching to offset 64 lacks a full 4-byte instruction
        let mut short_entry = image(66);
        let h66 = ImageHeader { code0: branch_to(64), text_offset: KERNEL_ADDR_R, image_size: 4096, flags: IMAGE_FLAGS_4K_ANYWHERE };
        short_entry[..IMAGE_HEADER_LEN].copy_from_slice(&h66.encode());
        assert_eq!(Arm64ImageHeader::parse(&short_entry, SLOT), Err(ImageError::NoEntry));

        // 68-byte image branching to offset 64 has a complete 4-byte instruction
        let mut ok_entry = image(68);
        ok_entry[..IMAGE_HEADER_LEN].copy_from_slice(&h66.encode());
        assert!(Arm64ImageHeader::parse(&ok_entry, SLOT).is_ok());

        // Chunk encode rejects empty and > MAX_CHUNK_BYTES payloads
        let mut out = [0u8; MAX_PACKET_BYTES + 16];
        assert_eq!(OtaPacket::Chunk { session_id: ID, index: 0, data: &[] }.encode(&mut out), None);
        assert_eq!(OtaPacket::Chunk { session_id: ID, index: 0, data: &[0u8; MAX_CHUNK_BYTES + 1] }.encode(&mut out), None);
    }

    #[test]
    fn rk3566_ota_refuses_impossible_sizes_and_chunks() {
        let terms = |total_bytes, chunk_size| OtaPacket::Begin { session_id: ID, total_bytes, chunk_size, sha256: [0; 32] };
        let mut staging = vec![0; MAX_TRANSFER_BYTES + 1];
        // the smaller of slot and buffer counts
        for (buffer, slot) in [(5000, 8192), (8192, 5000)] {
            let mut rx = OtaReceiver::new(&mut staging[..buffer], slot);
            for (total, chunk) in [(5001, 1024), (u32::MAX, 1024), (63, 1024), (0, 1024), (5000, 0), (5000, 1025), (5000, 1), (5000, u16::MAX)] {
                assert_eq!(rx.handle(terms(total, chunk)), reject(OtaReject::BadSize), "{total} {chunk}");
                assert_eq!(rx.state(), OtaState::Idle);
            }
            assert_eq!(rx.handle(OtaPacket::Chunk { session_id: ID, index: 0, data: &[0; 1024] }), reject(OtaReject::NoSession));
            assert_eq!(rx.handle(terms(5000, 1024)), ack(0, 5, 0));
            for (index, len) in [(0, 1023), (0, 1), (4, 1024), (4, 903), (5, 904), (5, 0), (u16::MAX, 1024)] {
                assert_eq!(rx.handle(OtaPacket::Chunk { session_id: ID, index, data: &[0; 1024][..len] }), reject(OtaReject::BadChunk));
            }
            assert_eq!(rx.handle(OtaPacket::Chunk { session_id: ID, index: 4, data: &[0; 904] }), ack(1, 5, 0));
            // other terms, or another sender
            assert_eq!(rx.handle(terms(5000, 512)), reject(OtaReject::Busy));
            for packet in [OtaPacket::Commit { session_id: 1 }, OtaPacket::Abort { session_id: 1 }, OtaPacket::Chunk { session_id: 1, index: 0, data: &[0; 1024] }] {
                assert_eq!(rx.handle(packet), OtaReply::Reject { session_id: 1, code: OtaReject::NoSession });
            }
            assert_eq!(rx.handle(terms(5000, 1024)), ack(1, 5, 0));
        }

        // the last bit of the last word, at the most the map can hold
        let mut rx = OtaReceiver::new(&mut staging, usize::MAX);
        assert_eq!(rx.handle(terms(MAX_TRANSFER_BYTES as u32 + 1, 1024)), reject(OtaReject::BadSize));
        assert_eq!(rx.handle(terms(MAX_TRANSFER_BYTES as u32, 1024)), ack(0, 4096, 0));
        for index in (0..4096).rev() {
            let next = if index == 0 { 4096 } else { 0 };
            assert_eq!(rx.handle(OtaPacket::Chunk { session_id: ID, index, data: &[0; 1024] }), ack(4096 - index, 4096, next));
        }
        assert_eq!(rx.handle(OtaPacket::Commit { session_id: ID }), reject(OtaReject::BadImage));
    }

    #[test]
    fn rk3566_ota_takes_any_bytes_without_harm() {
        let image = image(3000);
        let mut staging = vec![0; 4096];
        let mut rx = OtaReceiver::new(&mut staging, 4096);
        let mut buf = [0; MAX_PACKET_BYTES + 1];
        // every packet cut short or one byte too long is no packet, except a chunk, whose length is its own
        for packet in [begin(&image, 1024), OtaPacket::Commit { session_id: ID }, OtaPacket::Abort { session_id: ID }] {
            let len = packet.encode(&mut buf).unwrap();
            for cut in (0..len).chain([len + 1]) { assert_eq!(rx.on_datagram(&buf[..cut]), None); }
        }
        let len = chunk(&image, 1024, 0).encode(&mut buf).unwrap();
        for cut in (0..=12).chain([len + 1]) { assert_eq!(rx.on_datagram(&buf[..cut]), None); }

        // noise behind a right prefix, of few session ids, so that it meets open transfers
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x };
        for _ in 0..20_000 {
            let len = next() as usize % 64;
            for b in &mut buf[..len.max(10)] { *b = next() as u8; }
            buf[..5].copy_from_slice(b"MOTA\x01");
            buf[5] = next() as u8 % 6;
            buf[6..10].copy_from_slice(&(next() as u32 % 2).to_le_bytes());
            if next() % 2 == 0 { buf[11..14].fill(0); buf[15] &= 3; }
            rx.on_datagram(&buf[..len]);
            assert!(!matches!(rx.state(), OtaState::Verified { .. }));
        }
        rx.reset();
        assert_eq!(transfer(&mut rx, begin(&image, 1024), &image), OtaReply::Ready { session_id: ID });
    }
}
