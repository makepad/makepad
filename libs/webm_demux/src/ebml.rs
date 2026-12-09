#![forbid(unsafe_code)]

//! Total, bounds-checked EBML VINT and scalar primitives (RFC 8794 / RFC 9559).
//!
//! Every reader returns `Ok(None)` when a streaming buffer needs more bytes, or
//! `Err(WebmError::Malformed(..))` on invalid encodings — never panics on hostile bytes.

use crate::WebmError;

/// Maximum child elements accepted inside one bounded master element (`EBML`, `Info`, `Tracks`, etc.).
const MAX_CHILD_ELEMENTS: usize = 4096;

/// Read a 1–4 byte EBML Element ID (preserving its leading VINT marker bit).
/// Returns `Ok(None)` when `b` needs more bytes.
pub fn read_element_id(b: &[u8]) -> Result<Option<(u32, usize)>, WebmError> {
    let Some(&first) = b.first() else {
        return Ok(None);
    };
    if first == 0 {
        return Err(WebmError::Malformed("zero EBML element ID"));
    }
    let width = first.leading_zeros() as usize + 1;
    if width > 4 {
        return Err(WebmError::Malformed("EBML element ID exceeds 4 bytes"));
    }
    if b.len() < width {
        return Ok(None);
    }
    let mut id = 0u32;
    for &byte in &b[..width] {
        id = (id << 8) | u32::from(byte);
    }
    // RFC 8794 §5: VINT_DATA of an Element ID must not be all-0 or all-1.
    let data_bits = 7 * width;
    let data_mask = (1u32 << data_bits) - 1;
    let data = id & data_mask;
    if data == 0 || data == data_mask {
        return Err(WebmError::Malformed("reserved EBML element ID"));
    }
    Ok(Some((id, width)))
}

/// Read a 1–8 byte EBML data-size VINT (masking out the marker bit).
/// Returns `Ok(Some((None, len)))` for unknown-size sentinel (all VINT_DATA bits 1),
/// `Ok(Some((Some(size), len)))` for a known size, or `Ok(None)` if `b` needs more bytes.
pub fn read_vint_size(b: &[u8]) -> Result<Option<(Option<u64>, usize)>, WebmError> {
    let Some(&first) = b.first() else {
        return Ok(None);
    };
    if first == 0 {
        return Err(WebmError::Malformed("zero EBML VINT size"));
    }
    let width = first.leading_zeros() as usize + 1;
    if width > 8 {
        return Err(WebmError::Malformed("EBML VINT exceeds 8 bytes"));
    }
    if b.len() < width {
        return Ok(None);
    }
    let mask = if width == 8 {
        0u8
    } else {
        (1u8 << (8 - width)) - 1
    };
    let mut val = u64::from(first & mask);
    for &byte in &b[1..width] {
        val = (val << 8) | u64::from(byte);
    }
    let all_ones = (1u64 << (7 * width)) - 1;
    if val == all_ones {
        Ok(Some((None, width)))
    } else {
        Ok(Some((Some(val), width)))
    }
}

/// Read an unsigned EBML VINT (for Block `TrackNumber` and first EBML lace size).
pub fn read_vint_unsigned(b: &[u8]) -> Result<Option<(u64, usize)>, WebmError> {
    let Some(&first) = b.first() else {
        return Ok(None);
    };
    if first == 0 {
        return Err(WebmError::Malformed("zero VINT"));
    }
    let width = first.leading_zeros() as usize + 1;
    if width > 8 {
        return Err(WebmError::Malformed("VINT exceeds 8 bytes"));
    }
    if b.len() < width {
        return Ok(None);
    }
    let mask = if width == 8 {
        0u8
    } else {
        (1u8 << (8 - width)) - 1
    };
    let mut val = u64::from(first & mask);
    for &byte in &b[1..width] {
        val = (val << 8) | u64::from(byte);
    }
    Ok(Some((val, width)))
}

/// Read a signed EBML VINT delta for EBML lacing (RFC 9559 §10.3.3).
pub fn read_vint_signed(b: &[u8]) -> Result<Option<(i64, usize)>, WebmError> {
    let Some((raw, width)) = read_vint_unsigned(b)? else {
        return Ok(None);
    };
    let bias = (1i64 << (7 * width - 1)) - 1;
    let signed = (raw as i64)
        .checked_sub(bias)
        .ok_or(WebmError::Malformed("signed VINT overflow"))?;
    Ok(Some((signed, width)))
}

/// Decode a big-endian unsigned integer element payload (0..=8 bytes).
pub fn read_uint(b: &[u8]) -> Result<u64, WebmError> {
    if b.len() > 8 {
        return Err(WebmError::Malformed("EBML uint exceeds 8 bytes"));
    }
    let mut val = 0u64;
    for &byte in b {
        val = (val << 8) | u64::from(byte);
    }
    Ok(val)
}

/// Decode a big-endian two's-complement signed integer element payload (0..=8 bytes).
pub fn read_sint(b: &[u8]) -> Result<i64, WebmError> {
    if b.is_empty() {
        return Ok(0);
    }
    if b.len() > 8 {
        return Err(WebmError::Malformed("EBML sint exceeds 8 bytes"));
    }
    let sign_extend = (b[0] & 0x80) != 0;
    let mut val = if sign_extend { u64::MAX } else { 0u64 };
    for &byte in b {
        val = (val << 8) | u64::from(byte);
    }
    Ok(val as i64)
}

/// Decode an EBML IEEE-754 float element payload (0, 4, or 8 bytes).
pub fn read_float(b: &[u8]) -> Result<f64, WebmError> {
    match b.len() {
        0 => Ok(0.0),
        4 => Ok(f64::from(f32::from_be_bytes([b[0], b[1], b[2], b[3]]))),
        8 => Ok(f64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ])),
        _ => Err(WebmError::Malformed("EBML float length")),
    }
}

/// Parse all child elements of a complete, bounded master element payload.
pub fn parse_children(data: &[u8]) -> Result<Vec<(u32, &[u8])>, WebmError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let (id, id_len) =
            read_element_id(&data[pos..])?.ok_or(WebmError::Malformed("truncated child ID"))?;
        pos += id_len;
        let (size_opt, sz_len) =
            read_vint_size(&data[pos..])?.ok_or(WebmError::Malformed("truncated child size"))?;
        pos += sz_len;
        let size_u64 = size_opt.ok_or(WebmError::Malformed("unknown size inside bounded element"))?;
        let size = usize::try_from(size_u64).map_err(|_| WebmError::TooLarge)?;
        let end = pos
            .checked_add(size)
            .filter(|&e| e <= data.len())
            .ok_or(WebmError::Malformed("child element exceeds parent"))?;
        out.push((id, &data[pos..end]));
        pos = end;
        if out.len() > MAX_CHILD_ELEMENTS {
            return Err(WebmError::Malformed("too many EBML child elements"));
        }
    }
    Ok(out)
}
