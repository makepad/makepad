#![allow(clippy::excessive_precision)]

use crate::enc::log_table_8::logs_8;

#[cfg(feature = "float64")]
pub type floatX = f64;

#[cfg(not(feature = "float64"))]
pub type floatX = f32;

#[inline(always)]
pub fn FastLog2u16(v: u16) -> floatX {
    crate::enc::log_table_16::log2_u16(v)
}

#[cfg(feature = "std")]
#[inline(always)]
pub fn FastLog2(v: u64) -> floatX {
    if v < 256 {
        logs_8[v as usize]
    } else {
        (v as f32).log2() as floatX
    }
}

#[cfg(not(feature = "std"))]
#[inline(always)]
pub fn FastLog2(v: u64) -> floatX {
    if v < 256 {
        logs_8[v as usize]
    } else {
        FastLog2u64(v)
    }
}

#[cfg(feature = "std")]
#[inline(always)]
pub fn FastLog2f64(v: u64) -> floatX {
    if v < 256 {
        logs_8[v as usize]
    } else {
        (v as floatX).log2()
    }
}

#[cfg(not(feature = "std"))]
#[inline(always)]
pub fn FastLog2f64(v: u64) -> floatX {
    FastLog2(v) as floatX
}

#[inline]
pub fn FastLog2u64(v: u64) -> floatX {
    let bsr_8 = 56i8 - v.leading_zeros() as i8;
    let offset = bsr_8 & -((bsr_8 >= 0) as i8);
    (offset as floatX) + logs_8[(v >> offset) as usize]
}

#[inline(always)]
pub fn FastLog2u32(v: i32) -> floatX {
    let bsr_8 = 24i8 - v.leading_zeros() as i8;
    let offset = bsr_8 & -((bsr_8 >= 0) as i8);
    (offset as floatX) + logs_8[(v >> offset) as usize]
}

#[inline(always)]
pub fn xFastLog2u16(v: u16) -> floatX {
    let bsr_8 = 8i8 - v.leading_zeros() as i8;
    let offset = (bsr_8 & -((bsr_8 >= 0) as i8));
    (offset as floatX) + logs_8[(v >> offset) as usize]
}

#[cfg(feature = "std")]
#[inline(always)]
pub fn FastPow2(v: floatX) -> floatX {
    (2 as floatX).powf(v)
}

#[cfg(not(feature = "std"))]
#[inline(always)]
pub fn FastPow2(v: floatX) -> floatX {
    assert!(v >= 0 as floatX);
    let round_down = v as i32;
    let remainder = v - round_down as floatX;
    let mut x = 1 as floatX;
    // (1 + (x/n) * ln2) ^ n
    // let n = 8
    x += remainder * (0.693147180559945309417232121458 / 256.0) as floatX;
    x *= x;
    x *= x;
    x *= x;
    x *= x;
    x *= x;
    x *= x;
    x *= x;
    x *= x;

    (1 << round_down) as floatX * x
}

#[inline(always)]
pub fn Log2FloorNonZero(v: u64) -> u32 {
    63u32 ^ v.leading_zeros()
}

#[cfg(test)]
mod test {
    fn baseline_log2_floor_non_zero(mut n: u64) -> u32 {
        let mut result: u32 = 0;
        while {
            n >>= 1i32;
            n
        } != 0
        {
            result = result.wrapping_add(1);
        }
        result
    }

    #[test]
    fn log2floor_non_zero_works() {
        let examples = [
            4u64,
            254,
            256,
            1428,
            25412509,
            21350891256,
            65536,
            1258912591,
            60968101,
            1,
            12589125190825,
            105912059215091,
            0,
        ];
        for example in examples.iter() {
            let fast_version = super::Log2FloorNonZero(*example);
            let baseline_version = baseline_log2_floor_non_zero(*example);
            if *example != 0 {
                // make sure we don't panic when computing...but don't care about result
                assert_eq!(fast_version, baseline_version);
            }
        }
    }
    pub fn approx_eq(a: f64, b: f64, tol: f64) {
        let mut t0 = a - b;
        let mut t1 = b - a;
        if t0 < 0.0 {
            t0 = -t0;
        }
        if t1 < 0.0 {
            t1 = -t1;
        }
        if (!(t1 < tol)) {
            assert_eq!(a, b);
        }
        if (!(t0 < tol)) {
            assert_eq!(a, b);
        }
    }
    #[test]
    fn fast_log2_works() {
        let examples = [
            4u64,
            254,
            256,
            1428,
            25412509,
            21350891256,
            65536,
            1258912591,
            60968101,
            1,
            12589125190825,
            105912059215091,
            0,
        ];
        let tol = [
            0.00001, 0.0001, 0.0001, 0.005, 0.007, 0.008, 0.01, 0.01, 0.01, 0.000001, 0.01, 0.01,
            0.0001,
        ];
        for (index, example) in examples.iter().enumerate() {
            let fast_version = super::FastLog2(*example);
            if *example != 0 {
                // make sure we don't panic when computing...but don't care about result
                let baseline_version = (*example as f64).log2();
                approx_eq(fast_version as f64, baseline_version, tol[index]);
            } else {
                //assert_eq!(fast_version as f64, 0.0 as f64);
            }
        }
    }

    #[test]
    fn test_brotli_log_table_and_dict_spot_checks() {
        use crate::dictionary::kBrotliDictionary;
        use crate::enc::static_dict_lut::{static_dict_bucket, static_dict_word};

        for &(v, bits) in &[
            (0, 0),
            (1, 0),
            (31704, 0x416f3cf0),
            (32767, 0x416fffd2),
            (65535, 0x417fffe9),
        ] {
            assert_eq!((super::FastLog2u16(v) as f32).to_bits(), bits, "log2({})", v);
        }
        // The original decimal literal at 39407 rounds one f32 ULP below log2.
        #[cfg(not(all(feature = "float64", feature = "std")))]
        assert_eq!(super::FastLog2u16(39407), f32::from_bits(0x41744235) as super::floatX);
        #[cfg(all(feature = "float64", feature = "std"))]
        assert_eq!(super::FastLog2u16(39407), (39407.0f64).log2());
        for &(idx, bucket) in &[(0, 1), (1, 0), (32766, 31703), (32767, 0)] {
            assert_eq!(static_dict_bucket(idx), bucket, "bucket {}", idx);
        }
        for &(idx, expected) in &[(0, (0, 0, 0)), (1, (8, 0, 1002)), (31704, (138, 11, 347))] {
            let w = static_dict_word(idx);
            assert_eq!((w.len(), w.transform(), w.idx()), expected, "word {}", idx);
        }
        assert_eq!(&kBrotliDictionary[..4], b"time");
        assert_eq!(&kBrotliDictionary[122780..], &[0xa4, 0xe0, 0xa4, 0xbe]);
    }

    #[cfg(feature = "std")]
    #[test]
    fn test_brotli_lut_bit_exact_roundtrip() {
        use crate::enc::BrotliEncoderParams;
        use std::vec::Vec;

        let mut corpus = Vec::new();
        for row in 0u16..64 {
            corpus.extend_from_slice(b"The quick brown fox jumps over the lazy dog. Time and information: ");
            corpus.extend_from_slice(&(row * 257).to_le_bytes());
            corpus.push(b'\n');
        }
        // SHA-256 of each stream produced by the original literal tables.
        for &(quality, expected) in &[
            (0, "4c1aac0224aabf15952d1ec9bf479a7523ca07ea251023150cb33ed5c7f02395"),
            (4, "5225b50da86b0ab7774faee7ee6111045fcbc2fd4b52eb0e41a0c67a2e670bed"),
            (6, "782de343e1775dc0b36053480c5fd94c285239773b59ff2bb6bc6e3138476fa8"),
            (9, "782de343e1775dc0b36053480c5fd94c285239773b59ff2bb6bc6e3138476fa8"),
            (11, "285a0a793e8d470de5fff2874c5bbcc087784fb2049549a37f6b47b3adec905c"),
        ] {
            let params = BrotliEncoderParams {
                quality,
                lgwin: 16,
                ..BrotliEncoderParams::default()
            };
            let mut compressed = Vec::new();
            crate::BrotliCompress(&mut corpus.as_slice(), &mut compressed, &params).unwrap();
            let mut decoded = Vec::new();
            crate::BrotliDecompress(&mut compressed.as_slice(), &mut decoded).unwrap();
            assert_eq!(decoded, corpus, "round trip at quality {}", quality);
            assert_eq!(sha256_hex(&compressed), expected, "compressed bytes at quality {}", quality);
        }
    }

    // Keep the golden test runnable with the vendored crate's own dependencies.
    #[cfg(feature = "std")]
    fn sha256_hex(data: &[u8]) -> std::string::String {
        const INITIAL: [u32; 8] = [
            0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
            0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
        ];
        const K: [u32; 64] = [
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1,
            0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3,
            0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
            0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
            0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147,
            0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
            0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
            0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
            0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
            0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
            0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
        ];
        let bit_len = (data.len() as u64).wrapping_mul(8);
        let total_len = (data.len() + 9 + 63) / 64 * 64;
        let mut padded = vec![0_u8; total_len];
        padded[..data.len()].copy_from_slice(data);
        padded[data.len()] = 0x80;
        padded[total_len - 8..].copy_from_slice(&bit_len.to_be_bytes());
        let mut state = INITIAL;
        for chunk in padded.chunks_exact(64) {
            let mut words = [0_u32; 64];
            for (index, word) in chunk.chunks_exact(4).enumerate() {
                words[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
            }
            for index in 16..64 {
                let s0 = words[index - 15].rotate_right(7)
                    ^ words[index - 15].rotate_right(18)
                    ^ (words[index - 15] >> 3);
                let s1 = words[index - 2].rotate_right(17)
                    ^ words[index - 2].rotate_right(19)
                    ^ (words[index - 2] >> 10);
                words[index] = words[index - 16]
                    .wrapping_add(s0)
                    .wrapping_add(words[index - 7])
                    .wrapping_add(s1);
            }
            let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
            for index in 0..64 {
                let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
                let choice = (e & f) ^ ((!e) & g);
                let first = h
                    .wrapping_add(s1)
                    .wrapping_add(choice)
                    .wrapping_add(K[index])
                    .wrapping_add(words[index]);
                let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
                let majority = (a & b) ^ (a & c) ^ (b & c);
                let second = s0.wrapping_add(majority);
                h = g;
                g = f;
                f = e;
                e = d.wrapping_add(first);
                d = c;
                c = b;
                b = a;
                a = first.wrapping_add(second);
            }
            for (target, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
                *target = target.wrapping_add(value);
            }
        }
        state.iter().map(|word| format!("{:08x}", word)).collect()
    }
}
