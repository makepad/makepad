//! The blocks that the host and the firmware exchange: a header, then a payload.
//!
//! The header's format is [UNKNOWN]. That it is one 32-bit little-endian word is a working
//! assumption; where its fields are, and what its length counts, the caller must say.

use core::num::NonZeroU8;

pub const HEADER_LEN: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DciError {
    /// A field without bits, or one that leaves the 32-bit header.
    BadField,
    FieldsOverlap,
    /// A value has more bits than its field, or `other` has bits inside a field.
    ValueTooWide,
    /// The payload is not a whole number of length units. Padding is unknown, so none is added.
    PartialUnit,
    /// The scratch buffer is too small for the block.
    ScratchTooSmall,
    /// The bytes end before the block does.
    Truncated,
}

/// Bits of the header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitField {
    shift: u8,
    width: u8,
}

impl BitField {
    /// `width` bits from bit `shift` up.
    pub const fn new(shift: u8, width: u8) -> Result<Self, DciError> {
        if width == 0 || width > 32 || shift > 32 - width {
            return Err(DciError::BadField);
        }
        Ok(Self { shift, width })
    }

    const fn mask(self) -> u32 {
        (u32::MAX >> (32 - self.width)) << self.shift
    }

    const fn get(self, header: u32) -> u32 {
        (header & self.mask()) >> self.shift
    }

    fn place(self, value: u32) -> Result<u32, DciError> {
        if value > self.mask() >> self.shift {
            return Err(DciError::ValueTooWide);
        }
        Ok(value << self.shift)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block<'a> {
    pub id: u32,
    /// The header's bits outside both fields, in place. They are kept because their meaning is not
    /// known.
    pub other: u32,
    /// In the order on the wire.
    pub payload: &'a [u8],
}

#[derive(Clone, Copy, Debug)]
pub struct DciCodec {
    id: BitField,
    len: BitField,
    len_unit: NonZeroU8,
}

impl DciCodec {
    /// `len_unit` is the number of payload bytes that one step of the length field stands for.
    pub const fn new(id: BitField, len: BitField, len_unit: NonZeroU8) -> Result<Self, DciError> {
        if id.mask() & len.mask() != 0 {
            return Err(DciError::FieldsOverlap);
        }
        Ok(Self { id, len, len_unit })
    }

    /// Builds a block at the start of `scratch` and returns it.
    pub fn encode<'s>(&self, block: &Block, scratch: &'s mut [u8]) -> Result<&'s [u8], DciError> {
        let unit = usize::from(self.len_unit.get());
        if block.payload.len() % unit != 0 {
            return Err(DciError::PartialUnit);
        }
        if block.other & (self.id.mask() | self.len.mask()) != 0 {
            return Err(DciError::ValueTooWide);
        }
        let units = u32::try_from(block.payload.len() / unit).map_err(|_| DciError::ValueTooWide)?;
        let header = self.id.place(block.id)? | self.len.place(units)? | block.other;
        let out = HEADER_LEN
            .checked_add(block.payload.len())
            .and_then(|len| scratch.get_mut(..len))
            .ok_or(DciError::ScratchTooSmall)?;
        out[..HEADER_LEN].copy_from_slice(&header.to_le_bytes());
        out[HEADER_LEN..].copy_from_slice(block.payload);
        Ok(out)
    }

    /// Takes the first block off `bytes`, and returns it with what follows.
    pub fn decode<'b>(&self, bytes: &'b [u8]) -> Result<(Block<'b>, &'b [u8]), DciError> {
        let (header, rest) = bytes.split_first_chunk::<HEADER_LEN>().ok_or(DciError::Truncated)?;
        let header = u32::from_le_bytes(*header);
        let len = u64::from(self.len.get(header)) * u64::from(self.len_unit.get());
        let (payload, rest) = usize::try_from(len).ok().and_then(|len| rest.split_at_checked(len)).ok_or(DciError::Truncated)?;
        let other = header & !(self.id.mask() | self.len.mask());
        Ok((Block { id: self.id.get(header), other, payload }, rest))
    }
}
