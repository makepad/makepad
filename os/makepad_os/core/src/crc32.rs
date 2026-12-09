//! Reflected IEEE CRC-32, processing eight bytes per table step.
#![forbid(unsafe_code)]

const POLY: u32 = 0xEDB8_8320;

const fn tables() -> [[u32; 256]; 8] {
    let mut t = [[0; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { POLY ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut s = 1;
    while s < 8 {
        let mut i = 0;
        while i < 256 {
            let p = t[s - 1][i];
            t[s][i] = (p >> 8) ^ t[0][(p & 0xFF) as usize];
            i += 1;
        }
        s += 1;
    }
    t
}

static TABLES: [[u32; 256]; 8] = tables();

/// Running CRC-32/IEEE. Splitting the input anywhere preserves the checksum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crc32(u32);

impl Crc32 {
    pub const fn new() -> Self { Self(0xFFFF_FFFF) }

    pub fn update(&mut self, bytes: &[u8]) {
        let t = &TABLES;
        let mut crc = self.0;
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            let lo = u32::from_le_bytes([c[0], c[1], c[2], c[3]]) ^ crc;
            let hi = u32::from_le_bytes([c[4], c[5], c[6], c[7]]);
            crc = t[7][(lo & 0xFF) as usize] ^ t[6][((lo >> 8) & 0xFF) as usize]
                ^ t[5][((lo >> 16) & 0xFF) as usize] ^ t[4][(lo >> 24) as usize]
                ^ t[3][(hi & 0xFF) as usize] ^ t[2][((hi >> 8) & 0xFF) as usize]
                ^ t[1][((hi >> 16) & 0xFF) as usize] ^ t[0][(hi >> 24) as usize];
        }
        for &b in chunks.remainder() {
            crc = t[0][((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
        }
        self.0 = crc;
    }

    pub const fn finish(self) -> u32 { self.0 ^ 0xFFFF_FFFF }
}

impl Default for Crc32 {
    fn default() -> Self { Self::new() }
}

pub fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = Crc32::new();
    crc.update(bytes);
    crc.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_check_values() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_ieee(b""), 0);
        assert_eq!(crc32_ieee(b"The quick brown fox jumps over the lazy dog"), 0x414F_A339);
    }

    #[test]
    fn crc32_slice8_matches_bitwise_reference() {
        let mut seed = 0x3141_5926u32;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let buf: [u8; 4100 + 7] = core::array::from_fn(|_| random() as u8);
        let lengths: [usize; 64] = core::array::from_fn(|_| random() as usize % 4101);
        for offset in 0..8 {
            // Compute each prefix's bitwise reference once for this alignment.
            let mut reference = [0; 4101];
            let mut crc = u32::MAX;
            for (i, &b) in buf[offset..offset + 4100].iter().enumerate() {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if crc & 1 != 0 { (crc >> 1) ^ POLY } else { crc >> 1 };
                }
                reference[i + 1] = !crc;
            }
            for len in (0..=64).chain(4093..=4100).chain(lengths) {
                assert_eq!(crc32_ieee(&buf[offset..offset + len]), reference[len], "offset={offset} len={len}");
            }
        }
    }

    #[test]
    fn crc32_stream_matches_oneshot_at_every_split() {
        let bytes: [u8; 300] = core::array::from_fn(|i| i as u8);
        let expected = crc32_ieee(&bytes);
        for at in 0..=bytes.len() {
            let mut crc = Crc32::new();
            crc.update(&bytes[..at]);
            crc.update(&bytes[at..]);
            assert_eq!(crc.finish(), expected);
        }
    }

    #[test]
    fn crc32_tables_derive_from_table0() {
        assert_eq!(TABLES[0][1], 0x7707_3096);
        assert_eq!(TABLES[0][255], 0x2D02_EF8D);
        for k in 1..8 {
            for i in 0..256 {
                let prev = TABLES[k - 1][i];
                assert_eq!(TABLES[k][i], (prev >> 8) ^ TABLES[0][(prev & 0xFF) as usize]);
            }
        }
    }
}
