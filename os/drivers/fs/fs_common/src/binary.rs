//! Checked binary readers, IEEE CRC-32, UTF-16 decoders, and filesystem timestamp converters.
#![forbid(unsafe_code)]

use crate::{FsError, MAX_NAME_BYTES};
use alloc::string::String;
use alloc::vec::Vec;

/// Returns a checked subslice `buf[off..off+len]`, or `Err(FsError::Corrupt)` on overflow/OOB.
#[inline]
pub fn read_slice(buf: &[u8], off: usize, len: usize) -> Result<&[u8], FsError> {
    let end = off.checked_add(len).ok_or(FsError::Corrupt)?;
    buf.get(off..end).ok_or(FsError::Corrupt)
}

#[inline]
pub fn read_u8(buf: &[u8], off: usize) -> Result<u8, FsError> {
    buf.get(off).copied().ok_or(FsError::Corrupt)
}

#[inline]
pub fn read_u16_le(buf: &[u8], off: usize) -> Result<u16, FsError> {
    let s = read_slice(buf, off, 2)?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

#[inline]
pub fn read_u32_le(buf: &[u8], off: usize) -> Result<u32, FsError> {
    let s = read_slice(buf, off, 4)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

#[inline]
pub fn read_u64_le(buf: &[u8], off: usize) -> Result<u64, FsError> {
    let s = read_slice(buf, off, 8)?;
    Ok(u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
}

#[inline]
pub fn read_i16_le(buf: &[u8], off: usize) -> Result<i16, FsError> {
    let s = read_slice(buf, off, 2)?;
    Ok(i16::from_le_bytes([s[0], s[1]]))
}

#[inline]
pub fn read_i32_le(buf: &[u8], off: usize) -> Result<i32, FsError> {
    let s = read_slice(buf, off, 4)?;
    Ok(i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

#[inline]
pub fn read_i64_le(buf: &[u8], off: usize) -> Result<i64, FsError> {
    let s = read_slice(buf, off, 8)?;
    Ok(i64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
}

#[inline]
pub fn read_u16_be(buf: &[u8], off: usize) -> Result<u16, FsError> {
    let s = read_slice(buf, off, 2)?;
    Ok(u16::from_be_bytes([s[0], s[1]]))
}

#[inline]
pub fn read_u32_be(buf: &[u8], off: usize) -> Result<u32, FsError> {
    let s = read_slice(buf, off, 4)?;
    Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

#[inline]
pub fn read_u64_be(buf: &[u8], off: usize) -> Result<u64, FsError> {
    let s = read_slice(buf, off, 8)?;
    Ok(u64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
}

/// Streaming IEEE 802.3 CRC-32 (`0xEDB8_8320`, reflected).
#[derive(Clone, Copy, Debug)]
pub struct Crc32(u32);

impl Crc32 {
    pub const fn new() -> Self {
        Self(0xFFFF_FFFF)
    }

    pub fn update(&mut self, bytes: &[u8]) {
        for &b in bytes {
            let mut c = self.0 ^ u32::from(b);
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            self.0 = c;
        }
    }

    pub const fn finish(&self) -> u32 {
        self.0 ^ 0xFFFF_FFFF
    }
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

/// One-shot IEEE CRC-32 over `bytes`.
pub fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut c = Crc32::new();
    c.update(bytes);
    c.finish()
}

/// Decodes UTF-16 code units into UTF-8, replacing unpaired surrogates with U+FFFD.
pub fn decode_utf16_units(units: &[u16]) -> String {
    let mut out = String::with_capacity(units.len());
    for r in core::char::decode_utf16(units.iter().copied()) {
        out.push(r.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    out
}

/// Decodes little-endian UTF-16 bytes up to the first NUL (`0x0000`) unit or end of slice.
pub fn decode_utf16le_nul(bytes: &[u8]) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let u = u16::from_le_bytes([pair[0], pair[1]]);
        if u == 0 {
            break;
        }
        units.push(u);
    }
    decode_utf16_units(&units)
}

/// Decodes an entire little-endian UTF-16 byte slice (ignoring a trailing odd byte).
pub fn decode_utf16le(bytes: &[u8]) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        units.push(u16::from_le_bytes([pair[0], pair[1]]));
    }
    decode_utf16_units(&units)
}

/// Decodes an entire big-endian UTF-16 byte slice (Joliet UCS-2 / UTF-16BE).
pub fn decode_utf16be(bytes: &[u8]) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        units.push(u16::from_be_bytes([pair[0], pair[1]]));
    }
    decode_utf16_units(&units)
}

/// Converts a Gregorian UTC date/time to Unix epoch seconds using Howard Hinnant's algorithm.
/// Clamps out-of-range fields safely so corrupt timestamps never panic or overflow.
pub fn civil_to_unix_secs(year: i32, month: u8, day: u8, hour: u8, min: u8, sec: u8) -> i64 {
    let y = i64::from(year.clamp(1601, 9999));
    let m = i64::from(month.clamp(1, 12));
    let d = i64::from(day.clamp(1, 31));
    let h = i64::from(hour.min(23));
    let mi = i64::from(min.min(59));
    let s = i64::from(sec.min(59));

    let y_adj = y - if m <= 2 { 1 } else { 0 };
    let era = y_adj.div_euclid(400);
    let yoe = y_adj - era * 400; // [0, 399]
    let m_adj = if m > 2 { m - 3 } else { m + 9 }; // [0, 11]
    let doy = (153 * m_adj + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    let days = era * 146_097 + doe - 719_468; // days since 1970-01-01
    days * 86_400 + h * 3_600 + mi * 60 + s
}

/// Converts DOS date + time (FAT / exFAT) to Unix seconds.
/// `tz_offset_15m`: optional signed 15-minute UTC offset (as in exFAT `UtcOffset` with valid bit stripped).
pub fn dos_datetime_to_unix(date: u16, time: u16, tz_offset_15m: Option<i8>) -> i64 {
    if date == 0 {
        return 0;
    }
    let year = 1980 + i32::from((date >> 9) & 0x7F);
    let month = ((date >> 5) & 0x0F) as u8;
    let day = (date & 0x1F) as u8;
    let hour = ((time >> 11) & 0x1F) as u8;
    let min = ((time >> 5) & 0x3F) as u8;
    let sec = ((time & 0x1F) * 2) as u8;
    let local = civil_to_unix_secs(year, month, day, hour, min, sec);
    match tz_offset_15m {
        Some(tz) => local.saturating_sub(i64::from(tz) * 900),
        None => local,
    }
}

/// Converts an NTFS 64-bit FILETIME (100 ns ticks since 1601-01-01 UTC) to Unix seconds.
pub fn ntfs_filetime_to_unix(filetime_100ns: u64) -> i64 {
    const EPOCH_DIFF_SECS: i64 = 11_644_473_600;
    let secs = (filetime_100ns / 10_000_000) as i64;
    secs.saturating_sub(EPOCH_DIFF_SECS)
}

/// Converts a 7-byte ISO 9660 directory recording timestamp to Unix seconds.
pub fn iso_recording_time_to_unix(raw: &[u8; 7]) -> i64 {
    if raw[1] == 0 || raw[2] == 0 {
        return 0;
    }
    let year = 1900 + i32::from(raw[0]);
    let local = civil_to_unix_secs(year, raw[1], raw[2], raw[3], raw[4], raw[5]);
    let tz_15m = raw[6] as i8;
    local.saturating_sub(i64::from(tz_15m) * 900)
}

/// Validates a single filesystem directory entry name against the shared safety contract.
pub fn is_valid_entry_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && name != "."
        && name != ".."
        && !name.bytes().any(|b| b == b'/' || b == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_crc_utf16_and_timestamps_ok() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        // UTF-16LE with surrogate pair (U+1F680 rocket) and trailing NUL
        let rocket_le = [0x48, 0x00, 0x69, 0x00, 0x3D, 0xD8, 0x80, 0xDE, 0x00, 0x00, 0x41, 0x00];
        assert_eq!(decode_utf16le_nul(&rocket_le), "Hi\u{1F680}");
        // UTF-16BE
        let be = [0x00, 0x41, 0x00, 0x42];
        assert_eq!(decode_utf16be(&be), "AB");
        // Unix epoch 1970-01-01 00:00:00
        assert_eq!(civil_to_unix_secs(1970, 1, 1, 0, 0, 0), 0);
        // 2026-01-01 00:00:00 UTC = 1767225600
        assert_eq!(civil_to_unix_secs(2026, 1, 1, 0, 0, 0), 1_767_225_600);
        // NTFS FILETIME for 1970-01-01
        assert_eq!(ntfs_filetime_to_unix(116_444_736_000_000_000), 0);
        // DOS date 2026-01-01: (2026-1980=46)<<9 | 1<<5 | 1
        let dos_date = (46u16 << 9) | (1u16 << 5) | 1u16;
        assert_eq!(dos_datetime_to_unix(dos_date, 0, None), 1_767_225_600);
        assert_eq!(dos_datetime_to_unix(dos_date, 0, Some(4)), 1_767_225_600 - 3600);
        assert!(is_valid_entry_name("hello.txt"));
        assert!(!is_valid_entry_name(""));
        assert!(!is_valid_entry_name("."));
        assert!(!is_valid_entry_name(".."));
        assert!(!is_valid_entry_name("a/b"));
        assert!(!is_valid_entry_name("a\0b"));
    }
}
