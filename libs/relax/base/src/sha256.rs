//! SHA-256 (FIPS 180-4): the checksums the crates.io index gives for each .crate, and Relax's content digests.
//! Build scripts include this file by path (stamp_build.rs), so it uses std alone and has only the functions they
//! call; its kernels are those of makepad-core-util's sha256.rs, which also streams and hashes batches.

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3,
    0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
    0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
    0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

const H0: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];

fn block(h: &mut [u32; 8], b: &[u8; 64]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
    }
    let [mut a, mut bb, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ (!e & g);
        let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & bb) ^ (a & c) ^ (bb & c);
        let t2 = s0.wrapping_add(maj);
        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = bb;
        bb = a;
        a = t1.wrapping_add(t2);
    }
    for (x, y) in h.iter_mut().zip([a, bb, c, d, e, f, g, hh]) {
        *x = x.wrapping_add(y);
    }
}

fn software(h: &mut [u32; 8], blocks: &[[u8; 64]]) {
    for b in blocks {
        block(h, b);
    }
}

type Compress = fn(&mut [u32; 8], &[[u8; 64]]);

/// The fastest block compressor this CPU has, chosen once per thread. One that disagrees with `software` stays unused.
fn compressor() -> Compress {
    thread_local! {
        static CHOSEN: std::cell::Cell<Option<Compress>> = const { std::cell::Cell::new(None) };
    }
    CHOSEN.with(|chosen| match chosen.get() {
        Some(kernel) => kernel,
        None => {
            let kernel = hw::supported().into_iter().flatten().find(|k| agrees(*k)).unwrap_or(software);
            chosen.set(Some(kernel));
            kernel
        }
    })
}

/// SHA-256("abc") as FIPS 180-4 publishes it, then a run that chains blocks.
fn agrees(kernel: Compress) -> bool {
    let mut abc = [0u8; 64];
    abc[..4].copy_from_slice(b"abc\x80");
    abc[63] = 24;
    let run: [[u8; 64]; 3] = std::array::from_fn(|b| std::array::from_fn(|i| (i as u8).wrapping_mul(167).wrapping_add(b as u8 * 59)));
    let (mut short, mut got, mut want) = (H0, H0, H0);
    kernel(&mut short, &[abc]);
    kernel(&mut got, &run);
    software(&mut want, &run);
    short == [0xba7816bf, 0x8f01cfea, 0x414140de, 0x5dae2223, 0xb00361a3, 0x96177a9c, 0xb410ff61, 0xf20015ad] && got == want
}

mod hw {
    use super::Compress;

    /// This CPU's kernels, fastest first.
    pub fn supported() -> [Option<Compress>; 2] {
        #[cfg(target_arch = "aarch64")]
        {
            let sha2 = std::arch::is_aarch64_feature_detected!("sha2");
            // SAFETY: the kernel is handed out only where its feature was detected.
            return [sha2.then_some(|h, b| unsafe { aarch64::compress(h, b) }), None];
        }
        #[cfg(target_arch = "x86_64")]
        {
            let sha_ni = std::is_x86_feature_detected!("sha") && std::is_x86_feature_detected!("ssse3") && std::is_x86_feature_detected!("sse4.1");
            // SAFETY: each kernel is handed out only where its features were detected.
            let sha_ni = sha_ni.then_some((|h, b| unsafe { x86_64::compress(h, b) }) as Compress);
            #[cfg(target_feature = "avx2")]
            if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("bmi1") && std::is_x86_feature_detected!("bmi2") {
                // SAFETY: as above.
                return [sha_ni, Some(|h, b| unsafe { avx2::compress(h, b) })];
            }
            return [sha_ni, None];
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        [None, None]
    }

    /// Each pair of SHA2 instructions advances both halves of the state
    /// by four rounds. At the same time, expand four words for round i+16.
    #[cfg(target_arch = "aarch64")]
    pub mod aarch64 {
        use core::arch::aarch64::*;

        #[target_feature(enable = "sha2")]
        pub unsafe fn compress(h: &mut [u32; 8], blocks: &[[u8; 64]]) {
            // SAFETY: the two state vectors span h, each input has four
            // complete vectors, and every round reads four consecutive K.
            let mut abcd = vld1q_u32(h.as_ptr());
            let mut efgh = vld1q_u32(h.as_ptr().add(4));
            for chunk in blocks {
                let read = |ptr| {
                    let bytes = vld1q_u8(ptr);
                    #[cfg(target_endian = "little")]
                    let bytes = vrev32q_u8(bytes);
                    vreinterpretq_u32_u8(bytes)
                };
                let p = chunk.as_ptr();
                let mut a = read(p);
                let mut b = read(p.add(16));
                let mut c = read(p.add(32));
                let mut d = read(p.add(48));
                let saved = (abcd, efgh);
                for i in 0..16 {
                    let wk = vaddq_u32(a, vld1q_u32(super::super::K.as_ptr().add(4 * i)));
                    let prev = abcd;
                    abcd = vsha256hq_u32(abcd, efgh, wk);
                    efgh = vsha256h2q_u32(efgh, prev, wk);
                    let next = if i < 12 { vsha256su1q_u32(vsha256su0q_u32(a, b), c, d) } else { a };
                    (a, b, c, d) = (b, c, d, next);
                }
                abcd = vaddq_u32(abcd, saved.0);
                efgh = vaddq_u32(efgh, saved.1);
            }
            vst1q_u32(h.as_mut_ptr(), abcd);
            vst1q_u32(h.as_mut_ptr().add(4), efgh);
        }
    }

    /// The round instruction takes ABEF and CDGH in descending lane order.
    /// Keep that arrangement for the entire input.
    #[cfg(target_arch = "x86_64")]
    pub mod x86_64 {
        use core::arch::x86_64::*;

        #[target_feature(enable = "sha,sse2,ssse3,sse4.1")]
        pub unsafe fn compress(h: &mut [u32; 8], blocks: &[[u8; 64]]) {
            // SAFETY: the two unaligned state vectors span h, each input
            // has four complete vectors, and each K load covers four words.
            let dcba = _mm_loadu_si128(h.as_ptr().cast());
            let hgfe = _mm_loadu_si128(h.as_ptr().add(4).cast());
            let cdab = _mm_shuffle_epi32(dcba, 0xB1);
            let efgh = _mm_shuffle_epi32(hgfe, 0x1B);
            let mut abef = _mm_alignr_epi8(cdab, efgh, 8);
            let mut cdgh = _mm_blend_epi16(efgh, cdab, 0xF0);
            let swap = _mm_setr_epi8(3, 2, 1, 0, 7, 6, 5, 4, 11, 10, 9, 8, 15, 14, 13, 12);
            for chunk in blocks {
                let read = |ptr| _mm_shuffle_epi8(_mm_loadu_si128(ptr), swap);
                let p = chunk.as_ptr().cast::<__m128i>();
                let mut a = read(p);
                let mut b = read(p.add(1));
                let mut c = read(p.add(2));
                let mut d = read(p.add(3));
                let saved = (abef, cdgh);
                for i in 0..16 {
                    let k = _mm_loadu_si128(super::super::K.as_ptr().add(4 * i).cast());
                    let wk = _mm_add_epi32(a, k);
                    cdgh = _mm_sha256rnds2_epu32(cdgh, abef, wk);
                    abef = _mm_sha256rnds2_epu32(abef, cdgh, _mm_shuffle_epi32(wk, 0x0E));
                    let next = if i < 12 {
                        // MSG1 adds σ0 to W[t-16], then bring in W[t-7]
                        // across c,d before MSG2 adds the dependent σ1.
                        let base = _mm_add_epi32(_mm_sha256msg1_epu32(a, b), _mm_alignr_epi8(d, c, 4));
                        _mm_sha256msg2_epu32(base, d)
                    } else { a };
                    (a, b, c, d) = (b, c, d, next);
                }
                abef = _mm_add_epi32(abef, saved.0);
                cdgh = _mm_add_epi32(cdgh, saved.1);
            }
            let feba = _mm_shuffle_epi32(abef, 0x1B);
            let dchg = _mm_shuffle_epi32(cdgh, 0xB1);
            _mm_storeu_si128(h.as_mut_ptr().cast(), _mm_blend_epi16(feba, dchg, 0xF0));
            _mm_storeu_si128(h.as_mut_ptr().add(4).cast(), _mm_alignr_epi8(dchg, feba, 8));
        }
    }

    /// For x86-64 CPUs without the SHA instructions. Only in builds that target
    /// AVX2: MakepadOS's image may hold no AVX instruction at all.
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    pub mod avx2 {
        use core::arch::x86_64::*;

        /// Expand the message schedules of two consecutive blocks together,
        /// one per 128-bit half, then run each block's rounds on them.
        #[target_feature(enable = "avx2,bmi1,bmi2")]
        pub unsafe fn compress(h: &mut [u32; 8], blocks: &[[u8; 64]]) {
            // SAFETY: each block has four complete 128-bit vectors, K has
            // sixteen, and the schedule buffers hold sixteen each.
            let swap = _mm256_broadcastsi128_si256(_mm_setr_epi8(3, 2, 1, 0, 7, 6, 5, 4, 11, 10, 9, 8, 15, 14, 13, 12));
            for pair in blocks.chunks(2) {
                // The last block of an odd run fills both halves.
                let (p, q) = (pair[0].as_ptr().cast::<__m128i>(), pair[pair.len() - 1].as_ptr().cast::<__m128i>());
                let read = |i| _mm256_shuffle_epi8(_mm256_loadu2_m128i(q.add(i), p.add(i)), swap);
                let (mut a, mut b, mut c, mut d) = (read(0), read(1), read(2), read(3));
                let mut wk = [[0u32; 64]; 2];
                let [first, second] = &mut wk;
                for i in 0..16 {
                    let k = _mm256_broadcastsi128_si256(_mm_loadu_si128(super::super::K.as_ptr().add(4 * i).cast()));
                    let sum = _mm256_add_epi32(a, k);
                    _mm256_storeu2_m128i(second.as_mut_ptr().add(4 * i).cast(), first.as_mut_ptr().add(4 * i).cast(), sum);
                    let next = if i < 12 {
                        let t15 = _mm256_alignr_epi8(b, a, 4);
                        let t7 = _mm256_alignr_epi8(d, c, 4);
                        let base = _mm256_add_epi32(_mm256_add_epi32(a, t7), sigma0(t15));
                        // σ1 of W[t-2]: the first two new words take it from
                        // `d`, the last two from the first two.
                        let half = _mm256_add_epi32(base, sigma1(_mm256_srli_si256::<8>(d)));
                        _mm256_add_epi32(half, sigma1(_mm256_slli_si256::<8>(half)))
                    } else { a };
                    (a, b, c, d) = (b, c, d, next);
                }
                for wk in &wk[..pair.len()] {
                    rounds(h, wk);
                }
            }
        }

        #[inline]
        #[target_feature(enable = "avx2,bmi1,bmi2")]
        fn rounds(h: &mut [u32; 8], wk: &[u32; 64]) {
            let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
            for &wk in wk {
                let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
                // The two halves of ch share no set bit, so they add.
                let t1 = hh.wrapping_add(wk).wrapping_add(s1).wrapping_add(e & f).wrapping_add(!e & g);
                let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
                let maj = (a & b) ^ (a & c) ^ (b & c);
                (hh, g, f, e) = (g, f, e, d.wrapping_add(t1));
                (d, c, b, a) = (c, b, a, t1.wrapping_add(s0).wrapping_add(maj));
            }
            for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
                *x = x.wrapping_add(y);
            }
        }

        #[inline]
        #[target_feature(enable = "avx2")]
        fn ror<const R: i32, const L: i32>(x: __m256i) -> __m256i {
            const { assert!(R + L == 32) };
            _mm256_or_si256(_mm256_srli_epi32::<R>(x), _mm256_slli_epi32::<L>(x))
        }

        #[inline]
        #[target_feature(enable = "avx2")]
        fn xor3(a: __m256i, b: __m256i, c: __m256i) -> __m256i {
            _mm256_xor_si256(_mm256_xor_si256(a, b), c)
        }

        #[inline]
        #[target_feature(enable = "avx2")]
        fn sigma0(x: __m256i) -> __m256i {
            xor3(ror::<7, 25>(x), ror::<18, 14>(x), _mm256_srli_epi32::<3>(x))
        }

        #[inline]
        #[target_feature(enable = "avx2")]
        fn sigma1(x: __m256i) -> __m256i {
            xor3(ror::<17, 15>(x), ror::<19, 13>(x), _mm256_srli_epi32::<10>(x))
        }
    }
}

/// The SHA-256 digest of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    digest(data, compressor())
}

fn digest(data: &[u8], compress: Compress) -> [u8; 32] {
    let mut h = H0;
    let (blocks, rest) = data.as_chunks::<64>();
    if !blocks.is_empty() {
        compress(&mut h, blocks);
    }
    let mut tail = [0u8; 128];
    tail[..rest.len()].copy_from_slice(rest);
    tail[rest.len()] = 0x80;
    let n = if rest.len() < 56 { 64 } else { 128 };
    tail[n - 8..n].copy_from_slice(&(data.len() as u64).wrapping_mul(8).to_be_bytes());
    compress(&mut h, tail[..n].as_chunks::<64>().0);
    let mut out = [0u8; 32];
    for (i, x) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&x.to_be_bytes());
    }
    out
}

/// Lower-case hex of `sha256(data)`.
pub fn sha256_hex(data: &[u8]) -> String {
    sha256(data).iter().map(|b| format!("{:02x}", b)).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn known_digests() {
        // FIPS 180-4 examples
        assert_eq!(super::sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(super::sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(super::sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"), "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
        let a = vec![b'a'; 1_000_000];
        assert_eq!(super::sha256_hex(&a), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
    }

    /// Each of this CPU's kernels, every tail shape and vector alignment, then long runs.
    #[test]
    fn kernels_match_software() {
        let data: Vec<u8> = (0..1_000_100u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        for len in (0..=260usize).chain([4_095, 65_536, 1_000_003]) {
            let data = &data[len % 32..][..len];
            let expected = super::digest(data, super::software);
            assert_eq!(super::sha256(data), expected, "len {len}");
            for (i, kernel) in super::hw::supported().into_iter().enumerate() {
                let Some(kernel) = kernel else { continue };
                assert!(super::agrees(kernel), "kernel {i}");
                assert_eq!(super::digest(data, kernel), expected, "kernel {i} len {len}");
            }
        }
    }
}
