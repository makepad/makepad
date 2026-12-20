//! The pairing URI as a QR code. The symbol is built by `makepad-qr` (byte mode,
//! level M); pairing codes stay within version 6, which a small screen shows legibly.

use crate::PairError;
use makepad_qr::Qr;

/// What version 6 holds.
pub const MAX_PAYLOAD_BYTES: usize = 106;

/// Light modules a scanner needs around the symbol.
const QUIET_ZONE: usize = 4;

/// A square of modules, `true` = dark, without the quiet zone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QrMatrix(Qr);

impl QrMatrix {
    pub fn encode(payload: &[u8]) -> Result<Self, PairError> {
        if payload.len() > MAX_PAYLOAD_BYTES {
            return Err(PairError::TooLong);
        }
        Qr::encode(payload).map(Self).map_err(|_| PairError::TooLong)
    }

    pub fn size(&self) -> usize {
        self.0.size
    }

    pub fn get(&self, x: usize, y: usize) -> bool {
        self.0.get(x, y)
    }

    /// Two characters per module (`##` dark), with the quiet zone, for a terminal
    /// that shows dark text on a light background.
    pub fn to_ascii(&self) -> String {
        let side = self.size() + 2 * QUIET_ZONE;
        let mut out = String::with_capacity((2 * side + 1) * side);
        for y in 0..side {
            for x in 0..side {
                let dark = x >= QUIET_ZONE && y >= QUIET_ZONE && self.get(x - QUIET_ZONE, y - QUIET_ZONE);
                out.push_str(if dark { "##" } else { "  " });
            }
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uri::PairUri;

    /// ISO/IEC 18004 Table 9 at level M, versions 1..=6:
    /// (blocks, data codewords per block, error-correction codewords per block).
    const BLOCKS: [(usize, usize, usize); 6] = [(1, 16, 10), (1, 28, 16), (1, 44, 26), (2, 32, 18), (2, 43, 24), (4, 27, 16)];
    /// ISO/IEC 18004 Table C.1: the format words of level M, masks 0..=7.
    const FORMAT_M: [u32; 8] = [0x5412, 0x5125, 0x5E7C, 0x5B4B, 0x45F9, 0x40CE, 0x4F97, 0x4AA0];

    fn finder_or_format(size: usize, x: usize, y: usize) -> bool {
        (x < 9 && y < 9) || (x >= size - 8 && y < 9) || (x < 9 && y >= size - 8)
    }

    fn alignment(size: usize, x: usize, y: usize) -> bool {
        size > 21 && x.abs_diff(size - 7) <= 2 && y.abs_diff(size - 7) <= 2
    }

    /// The mask both format copies name.
    fn format_mask(qr: &QrMatrix) -> usize {
        let n = qr.size();
        let first = [(8, 0), (8, 1), (8, 2), (8, 3), (8, 4), (8, 5), (8, 7), (8, 8), (7, 8), (5, 8), (4, 8), (3, 8), (2, 8), (1, 8), (0, 8)];
        let word = |cells: &[(usize, usize)]| cells.iter().enumerate().fold(0, |w, (i, &(x, y))| w | (qr.get(x, y) as u32) << i);
        let second: Vec<_> = (0..15).map(|i| if i < 8 { (n - 1 - i, 8) } else { (8, n - 15 + i) }).collect();
        assert_eq!(word(&first), word(&second));
        FORMAT_M.iter().position(|&f| f == word(&first)).expect("a level M format word")
    }

    fn gf_mul(a: u8, b: u8) -> u8 {
        (0..8).rev().fold(0u32, |r, i| (r << 1) ^ ((r >> 7) * 0x11D) ^ ((b as u32 >> i & 1) * a as u32)) as u8
    }

    /// Reads a symbol as a scanner does: unmask, walk the zigzag, undo the block
    /// interleave, check every Reed-Solomon syndrome, take the byte segment.
    fn read(qr: &QrMatrix) -> Vec<u8> {
        let n = qr.size();
        let version = (n - 17) / 4;
        let mask = format_mask(qr);
        let mut bits = Vec::new();
        let (mut right, mut upward) = (n - 1, true);
        loop {
            for step in 0..n {
                let y = if upward { n - 1 - step } else { step };
                for x in [right, right - 1] {
                    if finder_or_format(n, x, y) || alignment(n, x, y) || x == 6 || y == 6 {
                        continue;
                    }
                    let flip = match mask {
                        0 => (x + y) % 2 == 0,
                        1 => y % 2 == 0,
                        2 => x % 3 == 0,
                        3 => (x + y) % 3 == 0,
                        4 => (x / 3 + y / 2) % 2 == 0,
                        5 => x * y % 2 + x * y % 3 == 0,
                        6 => (x * y % 2 + x * y % 3) % 2 == 0,
                        _ => ((x + y) % 2 + x * y % 3) % 2 == 0,
                    };
                    bits.push(qr.get(x, y) ^ flip);
                }
            }
            upward = !upward;
            if right == 1 {
                break;
            }
            right -= 2;
            if right == 6 {
                right = 5;
            }
        }
        let words: Vec<u8> = bits.chunks_exact(8).map(|c| c.iter().fold(0, |w, &b| w << 1 | b as u8)).collect();
        let (blocks, data_len, ec) = BLOCKS[version - 1];
        assert_eq!(words.len(), blocks * (data_len + ec));
        let mut data = Vec::new();
        for block in 0..blocks {
            let word: Vec<u8> = (0..data_len + ec).map(|i| words[i * blocks + block]).collect();
            let mut root = 1;
            for _ in 0..ec {
                assert_eq!(word.iter().fold(0, |acc, &c| gf_mul(acc, root) ^ c), 0, "syndrome");
                root = gf_mul(root, 2);
            }
            data.extend_from_slice(&word[..data_len]);
        }
        assert_eq!(data[0] >> 4, 0b0100, "byte mode");
        let len = usize::from(data[0] << 4 | data[1] >> 4);
        (0..len).map(|i| data[i + 1] << 4 | data[i + 2] >> 4).collect()
    }

    #[test]
    fn function_patterns_and_data_for_versions_1_to_6() {
        for (version, len) in [(1, 14), (2, 26), (3, 42), (4, 62), (5, 84), (6, 106)] {
            let payload: Vec<u8> = (0..len).map(|i| b'!' + (i * 7 % 90) as u8).collect();
            let qr = QrMatrix::encode(&payload).unwrap();
            let n = qr.size();
            assert_eq!(n, 17 + 4 * version);
            for (cx, cy) in [(3, 3), (n - 4, 3), (3, n - 4)] {
                for y in cy - 3..=cy + 3 {
                    for x in cx - 3..=cx + 3 {
                        assert_eq!(qr.get(x, y), x.abs_diff(cx).max(y.abs_diff(cy)) != 2, "finder {x},{y}");
                    }
                }
            }
            for i in 0..8 {
                // Separators.
                for (x, y) in [(i, 7), (7, i), (n - 1 - i, 7), (n - 8, i), (i, n - 8), (7, n - 1 - i)] {
                    assert!(!qr.get(x, y), "separator {x},{y}");
                }
            }
            for i in 8..n - 8 {
                assert_eq!((qr.get(i, 6), qr.get(6, i)), (i % 2 == 0, i % 2 == 0), "timing {i}");
            }
            if version > 1 {
                for y in n - 9..=n - 5 {
                    for x in n - 9..=n - 5 {
                        assert_eq!(qr.get(x, y), x.abs_diff(n - 7).max(y.abs_diff(n - 7)) != 1, "alignment {x},{y}");
                    }
                }
            }
            assert!(qr.get(8, n - 8), "dark module");
            assert_eq!(read(&qr), payload);
        }
    }

    #[test]
    fn pairing_uris_fit_and_oversize_is_refused() {
        for host in ["192.0.2.77", "makepad-scope-a4f2.local", "a-rather-long-device-host-name-0000.local"] {
            let uri = PairUri {
                scheme: "makepad-scope".to_string(),
                host: host.to_string(),
                port: 5560,
                pin: *b"482917",
                fp_prefix: "a1b2c3d4e5f60718".to_string(),
            };
            let text = uri.encode().unwrap();
            let qr = QrMatrix::encode(text.as_bytes()).unwrap();
            assert_eq!(read(&qr), text.as_bytes());
        }
        assert_eq!(QrMatrix::encode(&[b'a'; 107]), Err(PairError::TooLong));

        let qr = QrMatrix::encode(b"hello").unwrap();
        let ascii = qr.to_ascii();
        assert_eq!(ascii.lines().count(), 21 + 2 * QUIET_ZONE);
        assert!(ascii.lines().all(|line| line.len() == 2 * (21 + 2 * QUIET_ZONE)));
        assert!(ascii.lines().nth(QUIET_ZONE).unwrap().starts_with("        ##############  "));
    }
}
