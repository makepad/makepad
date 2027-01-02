//! Self-contained streaming SHA-256 (FIPS 180-4), the one implementation the
//! asset contract, the AI hub's download verification, the model document and
//! the flow engine share. Streaming, because model files are tens of GB and
//! blobs are hashed while they are written, never held in memory.

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

const H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

/// Incremental hasher, so a server can hash a manifest or blob while streaming
/// it instead of buffering the whole file.
#[derive(Clone)]
pub struct Sha256 {
    h: [u32; 8],
    block: [u8; 64],
    block_len: usize,
    total_len: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            h: H0,
            block: [0; 64],
            block_len: 0,
            total_len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.block_len > 0 {
            let take = (64 - self.block_len).min(data.len());
            self.block[self.block_len..self.block_len + take].copy_from_slice(&data[..take]);
            self.block_len += take;
            data = &data[take..];
            if self.block_len == 64 {
                let block = self.block;
                self.compress(core::slice::from_ref(&block));
                self.block_len = 0;
            }
            if data.is_empty() {
                // A still-partial buffered block must survive; the remainder
                // write below would zero block_len and drop it.
                return;
            }
        }
        let (blocks, rest) = data.as_chunks::<64>();
        if !blocks.is_empty() {
            self.compress(blocks);
        }
        self.block[..rest.len()].copy_from_slice(rest);
        self.block_len = rest.len();
    }

    /// `finalize` under the name the AI hub's callers use.
    pub fn finish(self) -> [u8; 32] {
        self.finalize()
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        let mut tail = [0u8; 128];
        tail[..self.block_len].copy_from_slice(&self.block[..self.block_len]);
        tail[self.block_len] = 0x80;
        // One padded block if the length fits, otherwise two.
        let tail_len = if self.block_len < 56 { 64 } else { 128 };
        tail[tail_len - 8..tail_len].copy_from_slice(&bit_len.to_be_bytes());
        self.compress(tail[..tail_len].as_chunks::<64>().0);
        let mut out = [0u8; 32];
        for (i, v) in self.h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
        }
        out
    }

    /// Run complete blocks through the fastest kernel this CPU has
    /// ([`hw::kernel`]): one that this process has checked against the
    /// software path below, which is the permanent fallback and the oracle.
    fn compress(&mut self, blocks: &[[u8; 64]]) {
        match hw::kernel() {
            hw::Kernel::Software => {
                for chunk in blocks {
                    Self::compress_sw(&mut self.h, chunk);
                }
            }
            // SAFETY: `kernel()` names a kernel only after detecting every
            // CPU feature that kernel is compiled for.
            #[cfg(target_arch = "aarch64")]
            hw::Kernel::Sha2 => unsafe { hw::aarch64::compress(&mut self.h, blocks) },
            #[cfg(target_arch = "x86_64")]
            hw::Kernel::ShaNi => unsafe { hw::x86_64::compress(&mut self.h, blocks) },
            #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
            hw::Kernel::Avx2 => unsafe { hw::avx2::compress(&mut self.h, blocks) },
        }
    }

    /// The portable software path (FIPS 180-4 reference schedule +
    /// compression). Never gated on CPU features, so it is always
    /// available as the fallback and as the correctness oracle every
    /// hardware kernel is checked against — see `tests::hardware_matches_software_oracle`.
    fn compress_sw(h: &mut [u32; 8], chunk: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d) = (h[0], h[1], h[2], h[3]);
        let (mut e, mut f, mut g, mut hh) = (h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
}

/// Keep the running hash in registers across blocks. Each kernel must
/// agree with the portable block compressor before it can process any
/// caller data.
mod hw {
    /// The block compressors a process can choose from.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum Kernel {
        Software,
        #[cfg(target_arch = "aarch64")]
        Sha2,
        #[cfg(target_arch = "x86_64")]
        ShaNi,
        #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
        Avx2,
    }

    /// The fastest kernel that this CPU supports AND that agrees with the
    /// software path on known input. Computed once: a kernel that is absent
    /// or disagrees stays unused for this process, which costs speed, never
    /// a wrong digest.
    pub fn kernel() -> Kernel {
        static KERNEL: std::sync::OnceLock<Kernel> = std::sync::OnceLock::new();
        *KERNEL.get_or_init(detect)
    }

    fn detect() -> Kernel {
        #[cfg(target_arch = "aarch64")]
        // SAFETY: the kernels run only where their feature was detected.
        if has_sha2()
            && agrees(|h, b| unsafe { aarch64::compress(h, b) })
            && agrees_batch(|h, b| unsafe { aarch64::compress_x2(h, b) })
        {
            return Kernel::Sha2;
        }
        #[cfg(target_arch = "x86_64")]
        {
            // SAFETY: as above.
            if has_sha_ni() && agrees(|h, b| unsafe { x86_64::compress(h, b) }) {
                return Kernel::ShaNi;
            }
            #[cfg(target_feature = "avx2")]
            // SAFETY: as above.
            if has_avx2()
                && agrees(|h, b| unsafe { avx2::compress(h, b) })
                && agrees_batch(|h, b| unsafe { avx2::compress_x8(h, b) })
            {
                return Kernel::Avx2;
            }
        }
        Kernel::Software
    }

    #[cfg(target_arch = "aarch64")]
    pub fn has_sha2() -> bool {
        std::arch::is_aarch64_feature_detected!("sha2")
    }

    #[cfg(target_arch = "x86_64")]
    pub fn has_sha_ni() -> bool {
        std::is_x86_feature_detected!("sha")
            && std::is_x86_feature_detected!("ssse3")
            && std::is_x86_feature_detected!("sse4.1")
    }

    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    pub fn has_avx2() -> bool {
        std::is_x86_feature_detected!("avx2")
            && std::is_x86_feature_detected!("bmi1")
            && std::is_x86_feature_detected!("bmi2")
    }

    /// SHA-256("abc") padded into its one 64-byte block, and the FIPS
    /// 180-4 published digest for it — the standard short test vector,
    /// independent of anything computed by this crate's own software path.
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    const ABC_BLOCK: [u8; 64] = {
        let mut b = [0u8; 64];
        b[0] = b'a';
        b[1] = b'b';
        b[2] = b'c';
        b[3] = 0x80;
        b[63] = 24; // bit length of "abc" = 3 bytes * 8
        b
    };
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    const ABC_DIGEST: [u32; 8] = [
        0xba7816bf, 0x8f01cfea, 0x414140de, 0x5dae2223, 0xb00361a3, 0x96177a9c, 0xb410ff61,
        0xf20015ad,
    ];

    /// The published vector, then a run long enough to chain blocks.
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    fn agrees(kernel: impl Fn(&mut [u32; 8], &[[u8; 64]])) -> bool {
        let mut abc = super::H0;
        kernel(&mut abc, &[ABC_BLOCK]);
        let run = lane_blocks(0);
        let (mut got, mut want) = (super::H0, super::H0);
        kernel(&mut got, &run);
        run.iter().for_each(|b| super::Sha256::compress_sw(&mut want, b));
        abc == ABC_DIGEST && got == want
    }

    /// Every lane gets its own input, so a lane swap shows.
    #[cfg(any(target_arch = "aarch64", all(target_arch = "x86_64", target_feature = "avx2")))]
    fn agrees_batch<const N: usize>(kernel: impl Fn(&mut [[u32; 8]; N], [&[[u8; 64]]; N])) -> bool {
        let runs: [_; N] = std::array::from_fn(|lane| lane_blocks(lane as u8));
        let (mut got, mut want) = ([super::H0; N], [super::H0; N]);
        kernel(&mut got, std::array::from_fn(|lane| &runs[lane][..]));
        for (h, run) in want.iter_mut().zip(&runs) {
            run.iter().for_each(|b| super::Sha256::compress_sw(h, b));
        }
        got == want
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    fn lane_blocks(lane: u8) -> [[u8; 64]; 3] {
        std::array::from_fn(|b| std::array::from_fn(|i| (i as u8 ^ lane).wrapping_mul(167).wrapping_add(b as u8 * 59)))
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

        /// [`compress`] over two messages at once, up to the shorter one's
        /// end. A round waits for the one before it, so a second message
        /// runs in cycles the first leaves idle.
        #[target_feature(enable = "sha2")]
        pub unsafe fn compress_x2(h: &mut [[u32; 8]; 2], blocks: [&[[u8; 64]]; 2]) {
            // SAFETY: as in `compress`, for each of the two states and inputs.
            let load = |p: *const u32| (vld1q_u32(p), vld1q_u32(p.add(4)));
            let (mut abcd0, mut efgh0) = load(h[0].as_ptr());
            let (mut abcd1, mut efgh1) = load(h[1].as_ptr());
            for (first, second) in blocks[0].iter().zip(blocks[1]) {
                let read = |ptr| {
                    let bytes = vld1q_u8(ptr);
                    #[cfg(target_endian = "little")]
                    let bytes = vrev32q_u8(bytes);
                    vreinterpretq_u32_u8(bytes)
                };
                let words = |p: *const u8| (read(p), read(p.add(16)), read(p.add(32)), read(p.add(48)));
                let (mut a0, mut b0, mut c0, mut d0) = words(first.as_ptr());
                let (mut a1, mut b1, mut c1, mut d1) = words(second.as_ptr());
                let saved = (abcd0, efgh0, abcd1, efgh1);
                for i in 0..16 {
                    let k = vld1q_u32(super::super::K.as_ptr().add(4 * i));
                    let (wk0, wk1) = (vaddq_u32(a0, k), vaddq_u32(a1, k));
                    let (prev0, prev1) = (abcd0, abcd1);
                    abcd0 = vsha256hq_u32(abcd0, efgh0, wk0);
                    abcd1 = vsha256hq_u32(abcd1, efgh1, wk1);
                    efgh0 = vsha256h2q_u32(efgh0, prev0, wk0);
                    efgh1 = vsha256h2q_u32(efgh1, prev1, wk1);
                    let (next0, next1) = if i < 12 {
                        (vsha256su1q_u32(vsha256su0q_u32(a0, b0), c0, d0), vsha256su1q_u32(vsha256su0q_u32(a1, b1), c1, d1))
                    } else { (a0, a1) };
                    (a0, b0, c0, d0) = (b0, c0, d0, next0);
                    (a1, b1, c1, d1) = (b1, c1, d1, next1);
                }
                abcd0 = vaddq_u32(abcd0, saved.0);
                efgh0 = vaddq_u32(efgh0, saved.1);
                abcd1 = vaddq_u32(abcd1, saved.2);
                efgh1 = vaddq_u32(efgh1, saved.3);
            }
            vst1q_u32(h[0].as_mut_ptr(), abcd0);
            vst1q_u32(h[0].as_mut_ptr().add(4), efgh0);
            vst1q_u32(h[1].as_mut_ptr(), abcd1);
            vst1q_u32(h[1].as_mut_ptr().add(4), efgh1);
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

        /// Eight messages at once, up to the shortest one's end: vector `i`
        /// of the state and of the schedule holds word `i` of every message.
        #[target_feature(enable = "avx2")]
        pub unsafe fn compress_x8(h: &mut [[u32; 8]; 8], blocks: [&[[u8; 64]]; 8]) {
            // SAFETY: each state is one complete vector and each block two.
            let swap = _mm256_broadcastsi128_si256(_mm_setr_epi8(3, 2, 1, 0, 7, 6, 5, 4, 11, 10, 9, 8, 15, 14, 13, 12));
            let load = |p: *const u32| _mm256_loadu_si256(p.cast());
            let add = |a, b| _mm256_add_epi32(a, b);
            let mut state = transpose([
                load(h[0].as_ptr()), load(h[1].as_ptr()), load(h[2].as_ptr()), load(h[3].as_ptr()),
                load(h[4].as_ptr()), load(h[5].as_ptr()), load(h[6].as_ptr()), load(h[7].as_ptr()),
            ]);
            let count = blocks.iter().map(|b| b.len()).min().unwrap_or(0);
            for at in 0..count {
                let read = |lane: usize, half: usize| _mm256_shuffle_epi8(load(blocks[lane][at].as_ptr().add(32 * half).cast()), swap);
                let words = |half| transpose([
                    read(0, half), read(1, half), read(2, half), read(3, half),
                    read(4, half), read(5, half), read(6, half), read(7, half),
                ]);
                let mut w = [_mm256_setzero_si256(); 16];
                w[..8].copy_from_slice(&words(0));
                w[8..].copy_from_slice(&words(1));
                let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = state;
                for i in 0..64 {
                    // The schedule is a ring: W[t] replaces W[t-16].
                    if i >= 16 {
                        let near = add(sigma1(w[(i - 2) & 15]), w[(i - 7) & 15]);
                        w[i & 15] = add(add(w[i & 15], sigma0(w[(i - 15) & 15])), near);
                    }
                    let s1 = xor3(ror::<6, 26>(e), ror::<11, 21>(e), ror::<25, 7>(e));
                    let ch = _mm256_xor_si256(g, _mm256_and_si256(e, _mm256_xor_si256(f, g)));
                    let wk = add(w[i & 15], _mm256_set1_epi32(super::super::K[i] as i32));
                    let t1 = add(add(hh, wk), add(s1, ch));
                    let s0 = xor3(ror::<2, 30>(a), ror::<13, 19>(a), ror::<22, 10>(a));
                    let maj = _mm256_or_si256(_mm256_and_si256(a, b), _mm256_and_si256(c, _mm256_or_si256(a, b)));
                    (hh, g, f, e) = (g, f, e, add(d, t1));
                    (d, c, b, a) = (c, b, a, add(t1, add(s0, maj)));
                }
                for (x, y) in state.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
                    *x = add(*x, y);
                }
            }
            for (h, lane) in h.iter_mut().zip(transpose(state)) {
                _mm256_storeu_si256(h.as_mut_ptr().cast(), lane);
            }
        }

        /// Rows to columns, eight by eight words.
        #[inline]
        #[target_feature(enable = "avx2")]
        fn transpose(r: [__m256i; 8]) -> [__m256i; 8] {
            let quad = |a, b, c, d| {
                let (ab_lo, ab_hi) = (_mm256_unpacklo_epi32(a, b), _mm256_unpackhi_epi32(a, b));
                let (cd_lo, cd_hi) = (_mm256_unpacklo_epi32(c, d), _mm256_unpackhi_epi32(c, d));
                [
                    _mm256_unpacklo_epi64(ab_lo, cd_lo), _mm256_unpackhi_epi64(ab_lo, cd_lo),
                    _mm256_unpacklo_epi64(ab_hi, cd_hi), _mm256_unpackhi_epi64(ab_hi, cd_hi),
                ]
            };
            let (x, y) = (quad(r[0], r[1], r[2], r[3]), quad(r[4], r[5], r[6], r[7]));
            let lo = |i: usize| _mm256_permute2x128_si256::<0x20>(x[i], y[i]);
            let hi = |i: usize| _mm256_permute2x128_si256::<0x31>(x[i], y[i]);
            [lo(0), lo(1), lo(2), lo(3), hi(0), hi(1), hi(2), hi(3)]
        }
    }
}

/// The digests of independent messages, in order. The CPUs with a kernel that
/// hashes several messages side by side gain most when neighbours are of about
/// equal length, such as the 64 KiB blocks of one file.
pub fn sha256_batch(messages: &[&[u8]]) -> Vec<[u8; 32]> {
    let mut out = Vec::with_capacity(messages.len());
    match hw::kernel() {
        // SAFETY: `kernel()` detected every feature these kernels need.
        #[cfg(target_arch = "aarch64")]
        hw::Kernel::Sha2 => {
            for group in messages.chunks(2) {
                hash_group(group, 2, |h, b| unsafe { hw::aarch64::compress_x2(h, b) }, &mut out);
            }
        }
        // SAFETY: as above.
        #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
        hw::Kernel::Avx2 => {
            for group in messages.chunks(8) {
                hash_group(group, 3, |h, b| unsafe { hw::avx2::compress_x8(h, b) }, &mut out);
            }
        }
        _ => out.extend(messages.iter().map(|m| sha256(m))),
    }
    out
}

/// Hash up to `N` messages: the blocks they all have side by side, and what is
/// left of each on its own. Idle lanes repeat the first message; a group of
/// fewer than `worth` is faster one by one.
#[cfg(any(target_arch = "aarch64", all(target_arch = "x86_64", target_feature = "avx2")))]
fn hash_group<const N: usize>(group: &[&[u8]], worth: usize, kernel: impl Fn(&mut [[u32; 8]; N], [&[[u8; 64]]; N]), out: &mut Vec<[u8; 32]>) {
    let shared = if group.len() < worth { 0 } else { group.iter().map(|m| m.len() / 64).min().unwrap_or(0) };
    let mut states = [H0; N];
    if shared > 0 {
        kernel(&mut states, std::array::from_fn(|lane| &group.get(lane).unwrap_or(&group[0]).as_chunks::<64>().0[..shared]));
    }
    for (message, h) in group.iter().zip(states) {
        let mut rest = Sha256 { h, total_len: 64 * shared as u64, ..Sha256::new() };
        rest.update(&message[64 * shared..]);
        out.push(rest.finalize());
    }
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize()
}

pub fn sha256_hex(data: &[u8]) -> String {
    to_hex(&sha256(data))
}

/// Lower-case hex of any byte string.
pub fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(&vec![b'a'; 1_000_000]),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
        // NIST FIPS 180-4 two-block message: 56 bytes forces the length field
        // into a second padded block, the exact boundary finalize() special-
        // cases. External vector, not self-consistency.
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn streaming_matches_oneshot() {
        let data: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        // The bulk kernels must accept unaligned, multi-block input.
        let data = &data[1..];
        let expected = hash_with(data, software);
        assert_eq!(sha256(data), expected);
        for split in [1usize, 7, 63, 64, 65, 4096, 99_999] {
            let mut h = Sha256::new();
            for chunk in data.chunks(split) {
                h.update(chunk);
            }
            assert_eq!(h.finalize(), expected, "split {split}");
        }
    }

    type Compress = fn(&mut [u32; 8], &[[u8; 64]]);

    fn software(h: &mut [u32; 8], blocks: &[[u8; 64]]) {
        blocks.iter().for_each(|b| Sha256::compress_sw(h, b));
    }

    /// Hash `data` end to end using ONLY `kernel` as the block compressor —
    /// the same block-splitting and FIPS 180-4 padding [`Sha256::update`] /
    /// [`Sha256::finalize`] use, just parameterized so a test can force
    /// a SPECIFIC kernel (software, or one architecture's hardware one)
    /// regardless of what `Sha256::compress`'s runtime dispatch would pick.
    fn hash_with(data: &[u8], kernel: Compress) -> [u8; 32] {
        let mut h = H0;
        let (blocks, rest) = data.as_chunks::<64>();
        kernel(&mut h, blocks);
        let bit_len = (data.len() as u64).wrapping_mul(8);
        let mut tail = [0u8; 128];
        tail[..rest.len()].copy_from_slice(rest);
        tail[rest.len()] = 0x80;
        let tail_len = if rest.len() < 56 { 64 } else { 128 };
        tail[tail_len - 8..tail_len].copy_from_slice(&bit_len.to_be_bytes());
        kernel(&mut h, tail[..tail_len].as_chunks::<64>().0);
        let mut out = [0u8; 32];
        for (i, v) in h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
        }
        out
    }

    /// A pseudo-random-looking but fully deterministic byte at index `i` —
    /// no `rand` dependency, just varied enough to exercise real bit
    /// patterns rather than a constant fill.
    fn fuzz_byte(i: usize) -> u8 {
        (i as u32).wrapping_mul(2_654_435_761).wrapping_add(i as u32 >> 3) as u8
    }

    /// Every single-stream kernel this CPU can run, chosen by dispatch or not.
    fn kernels() -> Vec<(&'static str, Compress)> {
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        let all = Vec::new();
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        let mut all: Vec<(&'static str, Compress)> = Vec::new();
        // SAFETY: each kernel is listed only where its features were detected.
        #[cfg(target_arch = "aarch64")]
        if hw::has_sha2() {
            all.push(("sha2", |h, b| unsafe { hw::aarch64::compress(h, b) }));
        }
        #[cfg(target_arch = "x86_64")]
        {
            if hw::has_sha_ni() {
                all.push(("sha-ni", |h, b| unsafe { hw::x86_64::compress(h, b) }));
            }
            #[cfg(target_feature = "avx2")]
            if hw::has_avx2() {
                all.push(("avx2", |h, b| unsafe { hw::avx2::compress(h, b) }));
            }
        }
        all
    }

    /// Every hardware kernel must be BYTE-IDENTICAL to the software oracle
    /// across every block-boundary shape and well past it.
    #[test]
    fn hardware_matches_software_oracle() {
        let kernels = kernels();
        // A kernel that fails its self-check would leave dispatch on software.
        assert_eq!(hw::kernel() == hw::Kernel::Software, kernels.is_empty());
        // Every length 0..=4096 covers every partial-block / padding-
        // boundary shape a real stream can produce, one byte at a time —
        // including the 55/56/64/119/120/128-byte edges finalize() special-
        // cases (one padded block vs two). Then many blocks back to back.
        // The start walks over every alignment of a vector.
        let data: Vec<u8> = (0..8_388_611 + 32).map(fuzz_byte).collect();
        for len in (0..=4096usize).chain([65_536, 1_000_003, 4_194_304, 8_388_611]) {
            let data = &data[len % 32..][..len];
            let expected = hash_with(data, software);
            assert_eq!(sha256(data), expected, "len {len}");
            for (name, kernel) in &kernels {
                assert_eq!(hash_with(data, *kernel), expected, "{name} len {len}");
            }
        }
    }

    /// Lanes of different content, alignment and length, with idle ones, on
    /// every multi-message kernel this CPU can run.
    #[test]
    fn batches_match_single_messages() {
        let data: Vec<u8> = (0..200_000).map(fuzz_byte).collect();
        let mut sets: Vec<Vec<&[u8]>> = Vec::new();
        for len in (0..=260usize).chain([65_536]) {
            sets.push((0..9).map(|lane| &data[lane * 131..][..len]).collect());
        }
        for count in 0..=17usize {
            sets.push((0..count).map(|lane| &data[lane * 77..][..1_000 + lane * 61]).collect());
        }
        for set in &sets {
            let expected: Vec<_> = set.iter().map(|m| hash_with(m, software)).collect();
            assert_eq!(sha256_batch(set), expected);
            // SAFETY: each kernel runs only where its features were detected.
            #[cfg(target_arch = "aarch64")]
            if hw::has_sha2() {
                let mut got = Vec::new();
                set.chunks(2).for_each(|g| hash_group(g, 1, |h, b| unsafe { hw::aarch64::compress_x2(h, b) }, &mut got));
                assert_eq!(got, expected);
            }
            #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
            if hw::has_avx2() {
                let mut got = Vec::new();
                set.chunks(8).for_each(|g| hash_group(g, 1, |h, b| unsafe { hw::avx2::compress_x8(h, b) }, &mut got));
                assert_eq!(got, expected);
            }
        }
    }
}
