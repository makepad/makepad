// SPDX-License-Identifier: MIT OR Apache-2.0
//! Little-endian fields in fixed-size firmware objects (§3–4).
pub(crate) fn put16(dst: &mut [u8], off: usize, value: u16) {
    dst[off..off + 2].copy_from_slice(&value.to_le_bytes());
}

pub(crate) fn put32(dst: &mut [u8], off: usize, value: u32) {
    dst[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

pub(crate) fn put64(dst: &mut [u8], off: usize, value: u64) {
    dst[off..off + 8].copy_from_slice(&value.to_le_bytes());
}

pub(crate) fn word(src: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(src[off..off + 4].try_into().unwrap())
}

pub(crate) fn quad(src: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(src[off..off + 8].try_into().unwrap())
}
