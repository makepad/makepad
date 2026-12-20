//! ITU-T G.711 segmented logarithmic quantizers for RTC and WebCodecs.
#![forbid(unsafe_code)]

/// G.711 mu-law has a sign, 3 bits of segment and 4 bits of step, all inverted.
#[inline]
pub fn ulaw(sample: i16) -> u8 {
    let size = (u32::from(sample.unsigned_abs()) + 132).min(32_767);
    let segment = size.ilog2() - 7;
    !(if sample < 0 { 0x80 } else { 0 } | (segment << 4 | (size >> (segment + 3) & 15)) as u8)
}

#[inline]
pub fn from_ulaw(byte: u8) -> i16 {
    let byte = !byte;
    let size = (((i16::from(byte & 15) << 3) + 132) << (byte >> 4 & 7)) - 132;
    if byte & 0x80 != 0 { -size } else { size }
}

/// G.711 A-law inverts even bits and sets the sign bit for nonnegative samples.
#[inline]
pub fn alaw(sample: i16) -> u8 {
    let size = if sample < 0 { !sample } else { sample } as u32;
    let segment = size.max(128).ilog2() - 7;
    (if sample < 0 { 0 } else { 0x80 } | (segment << 4 | (size >> (segment.max(1) + 3) & 15)) as u8) ^ 0x55
}

#[inline]
pub fn from_alaw(byte: u8) -> i16 {
    let byte = byte ^ 0x55;
    let (segment, step) = (byte >> 4 & 7, i16::from(byte & 15) << 4);
    let size = if segment == 0 { step + 8 } else { (step + 264) << (segment - 1) };
    if byte & 0x80 != 0 { size } else { -size }
}
