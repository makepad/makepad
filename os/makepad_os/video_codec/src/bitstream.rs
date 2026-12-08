#![forbid(unsafe_code)]

//! Annex-B / AVCC NAL framing, EPB unescaping/escaping, and bounds-checked
//! `BitReader` / `BitWriter` with Exp-Golomb (`ue(v)` / `se(v)`) and LEB128 helpers.

use crate::CodecError;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NalUnitType {
    NonIdrSlice = 1,
    IdrSlice = 5,
    Sei = 6,
    Sps = 7,
    Pps = 8,
    Aud = 9,
    EndOfSeq = 10,
    EndOfStream = 11,
    Filler = 12,
    Other(u8),
}

impl NalUnitType {
    pub fn from_u8(v: u8) -> Self {
        match v & 0x1F {
            1 => Self::NonIdrSlice,
            5 => Self::IdrSlice,
            6 => Self::Sei,
            7 => Self::Sps,
            8 => Self::Pps,
            9 => Self::Aud,
            10 => Self::EndOfSeq,
            11 => Self::EndOfStream,
            12 => Self::Filler,
            other => Self::Other(other),
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::NonIdrSlice => 1,
            Self::IdrSlice => 5,
            Self::Sei => 6,
            Self::Sps => 7,
            Self::Pps => 8,
            Self::Aud => 9,
            Self::EndOfSeq => 10,
            Self::EndOfStream => 11,
            Self::Filler => 12,
            Self::Other(v) => v & 0x1F,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NalUnit {
    pub nal_ref_idc: u8,
    pub nal_type: NalUnitType,
    /// Emulation-prevention-removed RBSP bytes (`0x00 0x00 0x03` -> `0x00 0x00`).
    pub rbsp: Vec<u8>,
}

/// Remove Annex-B emulation prevention bytes (`0x00 0x00 0x03` -> `0x00 0x00`).
pub fn strip_epb(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len());
    let mut zeros = 0u8;
    let mut i = 0usize;
    while i < payload.len() {
        let b = payload[i];
        if zeros >= 2 && b == 0x03 && payload.get(i + 1).is_some_and(|&n| n <= 0x03) {
            zeros = 0;
            i += 1;
            continue;
        }
        out.push(b);
        if b == 0 {
            zeros = zeros.saturating_add(1);
        } else {
            zeros = 0;
        }
        i += 1;
    }
    out
}

/// Insert Annex-B emulation prevention bytes (`0x00 0x00 0x00..=0x03` -> `0x00 0x00 0x03 ...`).
pub fn escape_epb(rbsp: &[u8], out: &mut Vec<u8>) {
    let mut zeros = 0u8;
    for &b in rbsp {
        if zeros >= 2 && b <= 0x03 {
            out.push(0x03);
            zeros = 0;
        }
        out.push(b);
        if b == 0 {
            zeros = zeros.saturating_add(1);
        } else {
            zeros = 0;
        }
    }
}

fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                return Some((i, i + 3));
            }
            if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                return Some((i, i + 4));
            }
        }
        i += 1;
    }
    None
}

fn build_nal_unit(raw_nal: &[u8]) -> Option<NalUnit> {
    if raw_nal.is_empty() {
        return None;
    }
    let header = raw_nal[0];
    if (header & 0x80) != 0 {
        return None;
    }
    let nal_ref_idc = (header >> 5) & 0x03;
    let nal_type = NalUnitType::from_u8(header & 0x1F);
    let rbsp = strip_epb(&raw_nal[1..]);
    Some(NalUnit {
        nal_ref_idc,
        nal_type,
        rbsp,
    })
}

/// Iterate Annex-B NAL units (`0x000001` or `0x00000001` start codes) and strip EPB (`0x03`) into RBSP.
pub fn parse_annex_b_nals(data: &[u8]) -> Vec<NalUnit> {
    let mut nals = Vec::new();
    let Some((_, mut start)) = find_start_code(data, 0) else {
        return nals;
    };
    while start < data.len() {
        let (next_sc, next_start) = match find_start_code(data, start) {
            Some((sc, ns)) => (sc, ns),
            None => (data.len(), data.len()),
        };
        let end = next_sc;
        if let Some(nal) = build_nal_unit(&data[start..end]) {
            nals.push(nal);
        }
        if next_start >= data.len() {
            break;
        }
        start = next_start;
    }
    nals
}

/// Convert AVCC (`[len_size][nal]...`) packet to NAL units with EPB stripped.
pub fn parse_avcc_nals(data: &[u8], len_size: usize) -> Result<Vec<NalUnit>, CodecError> {
    if !(1..=4).contains(&len_size) {
        return Err(CodecError::InvalidSyntax("invalid AVCC nal length size"));
    }
    let mut nals = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        if pos + len_size > data.len() {
            return Err(CodecError::TruncatedBitstream);
        }
        let mut len = 0usize;
        for &b in &data[pos..pos + len_size] {
            len = (len << 8) | usize::from(b);
        }
        pos += len_size;
        if len == 0 {
            continue;
        }
        let end = pos.checked_add(len).ok_or(CodecError::TruncatedBitstream)?;
        if end > data.len() {
            return Err(CodecError::TruncatedBitstream);
        }
        if let Some(nal) = build_nal_unit(&data[pos..end]) {
            nals.push(nal);
        }
        pos = end;
    }
    Ok(nals)
}

pub struct BitReader<'a> {
    bytes: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, bit_pos: 0 }
    }

    pub fn bit_pos(&self) -> usize {
        self.bit_pos
    }

    pub fn total_bits(&self) -> usize {
        self.bytes.len().saturating_mul(8)
    }

    pub fn bits_remaining(&self) -> usize {
        self.total_bits().saturating_sub(self.bit_pos)
    }

    pub fn byte_aligned(&self) -> bool {
        (self.bit_pos & 7) == 0
    }

    pub fn align_to_byte(&mut self) {
        let rem = self.bit_pos & 7;
        if rem != 0 {
            self.bit_pos = self.bit_pos.saturating_add(8 - rem).min(self.total_bits());
        }
    }

    pub fn read_bit(&mut self) -> Result<u8, CodecError> {
        let byte_idx = self.bit_pos >> 3;
        if byte_idx >= self.bytes.len() {
            return Err(CodecError::TruncatedBitstream);
        }
        let shift = 7 - (self.bit_pos & 7);
        let bit = (self.bytes[byte_idx] >> shift) & 1;
        self.bit_pos += 1;
        Ok(bit)
    }

    pub fn read_bool(&mut self) -> Result<bool, CodecError> {
        Ok(self.read_bit()? != 0)
    }

    pub fn read_bits(&mut self, n: u8) -> Result<u32, CodecError> {
        if n == 0 {
            return Ok(0);
        }
        if n > 32 {
            return Err(CodecError::InvalidSyntax("read_bits width > 32"));
        }
        if self.bits_remaining() < usize::from(n) {
            return Err(CodecError::TruncatedBitstream);
        }
        let mut val = 0u32;
        let mut rem = n;
        while rem > 0 {
            let byte_idx = self.bit_pos >> 3;
            let bit_off = (self.bit_pos & 7) as u8;
            let avail = 8 - bit_off;
            let take = rem.min(avail);
            let shift = avail - take;
            let mask = if take == 8 { 0xFF } else { (1u8 << take) - 1 };
            let chunk = (self.bytes[byte_idx] >> shift) & mask;
            val = (val << take) | u32::from(chunk);
            self.bit_pos += usize::from(take);
            rem -= take;
        }
        Ok(val)
    }

    pub fn peek_bits(&self, n: u8) -> Result<u32, CodecError> {
        let mut clone = BitReader {
            bytes: self.bytes,
            bit_pos: self.bit_pos,
        };
        clone.read_bits(n)
    }

    pub fn skip_bits(&mut self, n: usize) -> Result<(), CodecError> {
        if self.bits_remaining() < n {
            return Err(CodecError::TruncatedBitstream);
        }
        self.bit_pos += n;
        Ok(())
    }

    /// Unsigned Exp-Golomb `ue(v)` with max 31 leading zeros (rejects overflow).
    pub fn read_ue(&mut self) -> Result<u32, CodecError> {
        let mut zeros = 0u8;
        loop {
            let b = self.read_bit()?;
            if b == 1 {
                break;
            }
            zeros += 1;
            if zeros > 31 {
                return Err(CodecError::InvalidSyntax("ue(v) leading zero overflow"));
            }
        }
        if zeros == 0 {
            return Ok(0);
        }
        let suffix = u64::from(self.read_bits(zeros)?);
        let val = ((1u64 << zeros) - 1) + suffix;
        u32::try_from(val).map_err(|_| CodecError::InvalidSyntax("ue(v) u32 overflow"))
    }

    /// Signed Exp-Golomb `se(v)`.
    pub fn read_se(&mut self) -> Result<i32, CodecError> {
        let code = self.read_ue()?;
        if code == 0 {
            return Ok(0);
        }
        let mag = (u64::from(code) + 1) >> 1;
        if (code & 1) == 1 {
            i32::try_from(mag).map_err(|_| CodecError::InvalidSyntax("se(v) positive overflow"))
        } else {
            let neg = -(mag as i64);
            i32::try_from(neg).map_err(|_| CodecError::InvalidSyntax("se(v) negative overflow"))
        }
    }

    /// H.264 7.2 `more_rbsp_data()`: true if bits remain before the final trailing `1` stop bit.
    pub fn more_rbsp_data(&self) -> bool {
        if self.bits_remaining() == 0 {
            return false;
        }
        // Locate the last non-zero byte in the RBSP slice.
        let mut last_byte = self.bytes.len();
        while last_byte > 0 && self.bytes[last_byte - 1] == 0 {
            last_byte -= 1;
        }
        if last_byte == 0 {
            return false;
        }
        let b = self.bytes[last_byte - 1];
        let trailing_zeros = b.trailing_zeros() as usize;
        // Bit position of the rbsp_stop_one_bit (counted from MSB of byte 0).
        let stop_bit_pos = (last_byte - 1) * 8 + (7 - trailing_zeros);
        self.bit_pos < stop_bit_pos
    }

    pub fn byte_slice_from_aligned(&self) -> Result<&'a [u8], CodecError> {
        if !self.byte_aligned() {
            return Err(CodecError::InvalidSyntax("bit reader not byte-aligned"));
        }
        let byte_idx = self.bit_pos >> 3;
        self.bytes
            .get(byte_idx..)
            .ok_or(CodecError::TruncatedBitstream)
    }
}

/// Decode an AV1 unsigned LEB128 integer (up to 8 bytes, value `<= u32::MAX`).
pub fn read_leb128(data: &[u8], pos: &mut usize) -> Result<u64, CodecError> {
    let mut val = 0u64;
    for i in 0..8usize {
        let b = *data.get(*pos).ok_or(CodecError::TruncatedBitstream)?;
        *pos += 1;
        val |= u64::from(b & 0x7F) << (i * 7);
        if (b & 0x80) == 0 {
            if val > u64::from(u32::MAX) {
                return Err(CodecError::InvalidSyntax("leb128 exceeds u32::MAX"));
            }
            return Ok(val);
        }
    }
    Err(CodecError::InvalidSyntax("leb128 exceeds 8 bytes"))
}

#[derive(Clone, Debug, Default)]
pub struct BitWriter {
    buf: Vec<u8>,
    cur_byte: u8,
    bit_count: u8,
}

impl BitWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(bytes),
            cur_byte: 0,
            bit_count: 0,
        }
    }

    pub fn bit_len(&self) -> usize {
        self.buf.len() * 8 + usize::from(self.bit_count)
    }

    pub fn write_bit(&mut self, bit: u8) {
        self.cur_byte = (self.cur_byte << 1) | (bit & 1);
        self.bit_count += 1;
        if self.bit_count == 8 {
            self.buf.push(self.cur_byte);
            self.cur_byte = 0;
            self.bit_count = 0;
        }
    }

    pub fn write_bool(&mut self, flag: bool) {
        self.write_bit(u8::from(flag));
    }

    pub fn write_bits(&mut self, val: u32, n: u8) {
        for shift in (0..n).rev() {
            self.write_bit(((val >> shift) & 1) as u8);
        }
    }

    pub fn write_ue(&mut self, val: u32) {
        let code = u64::from(val) + 1;
        let bits = (64 - code.leading_zeros()) as u8;
        let zeros = bits - 1;
        for _ in 0..zeros {
            self.write_bit(0);
        }
        for shift in (0..bits).rev() {
            self.write_bit(((code >> shift) & 1) as u8);
        }
    }

    pub fn write_se(&mut self, val: i32) {
        let code: u32 = if val <= 0 {
            (val.unsigned_abs()).saturating_mul(2)
        } else {
            (val as u32).saturating_mul(2) - 1
        };
        self.write_ue(code);
    }

    pub fn write_rbsp_trailing_bits(&mut self) {
        self.write_bit(1);
        while self.bit_count != 0 {
            self.write_bit(0);
        }
    }

    pub fn align_zero(&mut self) {
        while self.bit_count != 0 {
            self.write_bit(0);
        }
    }

    pub fn write_aligned_bytes(&mut self, bytes: &[u8]) {
        self.align_zero();
        self.buf.extend_from_slice(bytes);
    }

    pub fn into_bytes(mut self) -> Vec<u8> {
        if self.bit_count != 0 {
            self.cur_byte <<= 8 - self.bit_count;
            self.buf.push(self.cur_byte);
            self.cur_byte = 0;
            self.bit_count = 0;
        }
        self.buf
    }

    /// Emit Annex-B 4-byte start code + NAL header + EPB-escaped RBSP bytes.
    pub fn finish_annex_b_nal(mut self, nal_ref_idc: u8, nal_type: u8, out: &mut Vec<u8>) {
        if self.bit_count != 0 {
            self.cur_byte <<= 8 - self.bit_count;
            self.buf.push(self.cur_byte);
        }
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        let header = ((nal_ref_idc & 0x03) << 5) | (nal_type & 0x1F);
        out.push(header);
        escape_epb(&self.buf, out);
    }
}
