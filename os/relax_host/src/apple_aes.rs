//! Native AES-GCM engine shared by the resident and native TLS adapter.
//! Round keys are the little-endian lanes expanded by makepad-os-net.

#[cfg(target_arch = "aarch64")]
use core::arch::aarch64::*;
#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::*;

pub(super) fn aes_available() -> bool {
    #[cfg(target_arch = "x86_64")]
    { std::is_x86_feature_detected!("aes") }
    #[cfg(target_arch = "aarch64")]
    { std::arch::is_aarch64_feature_detected!("aes") }
}

pub(super) fn ghash_available() -> bool {
    #[cfg(target_arch = "x86_64")]
    { std::is_x86_feature_detected!("pclmulqdq") }
    #[cfg(target_arch = "aarch64")]
    { std::arch::is_aarch64_feature_detected!("pmull") }
}

pub(super) fn available() -> bool {
    // The ARM resident's getauxval synthesizes both bits from ID_AA64ISAR0_EL1.
    aes_available() && ghash_available()
}

#[inline]
#[target_feature(enable = "aes")]
fn encrypt<const K: usize, const N: usize>(keys: &[u128; K], blocks: [u128; N]) -> [u128; N] {
    const { assert!(K == 11 || K == 15) };
    // SAFETY: all conversions are bit casts of initialized 128-bit integers
    // and vectors. The byte order is the AES state order on both targets.
    #[cfg(target_arch = "x86_64")]
    unsafe {
        let keys: &[__m128i; K] = core::mem::transmute(keys);
        let mut states = blocks.map(|b| _mm_xor_si128(core::mem::transmute(b), keys[0]));
        for &key in &keys[1..K - 1] {
            for s in &mut states {
                *s = _mm_aesenc_si128(*s, key);
            }
        }
        states.map(|s| core::mem::transmute(_mm_aesenclast_si128(s, keys[K - 1])))
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        let keys: &[uint8x16_t; K] = core::mem::transmute(keys);
        let mut states = blocks.map(|b| core::mem::transmute::<u128, uint8x16_t>(b));
        for &key in &keys[..K - 2] {
            for s in &mut states {
                *s = vaesmcq_u8(vaeseq_u8(*s, key));
            }
        }
        states.map(|s| core::mem::transmute(veorq_u8(vaeseq_u8(s, keys[K - 2]), keys[K - 1])))
    }
}

/// One AES encryption for a QUIC header sample or a single counter block.
pub(super) fn ecb<const K: usize>(keys: &[u128; K], block: &mut [u8; 16]) -> bool {
    if !aes_available() {
        return false;
    }
    // SAFETY: the CPU supports AES and the schedule has K initialized keys.
    let [encrypted] = unsafe { encrypt(keys, [u128::from_le_bytes(*block)]) };
    *block = encrypted.to_le_bytes();
    true
}

#[inline]
fn counter(nonce: &[u8; 12], n: u32) -> u128 {
    let mut block = [0; 16];
    block[..12].copy_from_slice(nonce);
    block[12..].copy_from_slice(&n.to_be_bytes());
    u128::from_le_bytes(block)
}

#[target_feature(enable = "aes")]
fn ctr<const K: usize>(keys: &[u128; K], nonce: &[u8; 12], data: &mut [u8]) {
    let mut n = 2u32;
    let prefix = counter(nonce, 0);
    let (groups, tail) = data.as_chunks_mut::<128>();
    for group in groups {
        let pads = encrypt::<K, 8>(keys, core::array::from_fn(|i| prefix | (((n + i as u32).to_be() as u128) << 96)));
        for (block, pad) in group.as_chunks_mut::<16>().0.iter_mut().zip(pads) {
            *block = (u128::from_le_bytes(*block) ^ pad).to_le_bytes();
        }
        n += 8;
    }
    for block in tail.chunks_mut(16) {
        let [pad] = encrypt(keys, [counter(nonce, n)]);
        for (byte, mask) in block.iter_mut().zip(pad.to_le_bytes()) {
            *byte ^= mask;
        }
        n = n.wrapping_add(1);
    }
}

pub(super) fn xor<const K: usize>(keys: &[u128; K], nonce: &[u8; 12], data: &mut [u8]) -> bool {
    if data.is_empty() {
        return aes_available();
    }
    if data.len() <= 16 {
        let mut pad = counter(nonce, 2).to_le_bytes();
        if !ecb(keys, &mut pad) {
            return false;
        }
        for (byte, mask) in data.iter_mut().zip(pad) {
            *byte ^= mask;
        }
        return true;
    }
    if !aes_available() {
        return false;
    }
    // SAFETY: CTR needs AES only.
    unsafe { ctr(keys, nonce, data) }
    true
}

// Read GHASH blocks as big-endian integers. In this reflected representation
// the reciprocal modulus is x^128 + x^127 + x^126 + x^121 + 1. Multiplying H
// by x compensates for the x^-128 in the two Montgomery reduction steps.
const POLY: u64 = 0xc200_0000_0000_0000;

// Accumulate Karatsuba products before reduction. Keep both halves in
// vector registers on x86, including the two carryless reduction products.
#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "pclmulqdq")]
fn fold<const N: usize>(blocks: [u128; N], powers: &[u128; 4]) -> u128 {
    let (mut lo, mut mid, mut hi) = (_mm_setzero_si128(), _mm_setzero_si128(), _mm_setzero_si128());
    for i in 0..N {
        // SAFETY: bit casts between initialized 128-bit values.
        let (a, b): (__m128i, __m128i) = unsafe {
            (core::mem::transmute(blocks[i]), core::mem::transmute(powers[N - i - 1]))
        };
        let ax = _mm_xor_si128(a, _mm_shuffle_epi32::<0x4e>(a));
        let bx = _mm_xor_si128(b, _mm_shuffle_epi32::<0x4e>(b));
        lo = _mm_xor_si128(lo, _mm_clmulepi64_si128::<0>(a, b));
        hi = _mm_xor_si128(hi, _mm_clmulepi64_si128::<0x11>(a, b));
        mid = _mm_xor_si128(mid, _mm_clmulepi64_si128::<0>(ax, bx));
    }
    mid = _mm_xor_si128(mid, _mm_xor_si128(lo, hi));
    lo = _mm_xor_si128(lo, _mm_slli_si128::<8>(mid));
    hi = _mm_xor_si128(hi, _mm_srli_si128::<8>(mid));
    let poly = _mm_cvtsi64_si128(POLY as i64);
    for _ in 0..2 {
        lo = _mm_xor_si128(_mm_shuffle_epi32::<0x4e>(lo), _mm_clmulepi64_si128::<0>(lo, poly));
    }
    // SAFETY: the reduced product is exactly 128 bits.
    unsafe { core::mem::transmute(_mm_xor_si128(lo, hi)) }
}

#[cfg(target_arch = "aarch64")]
#[inline]
#[target_feature(enable = "aes")]
fn fold<const N: usize>(blocks: [u128; N], powers: &[u128; 4]) -> u128 {
    // Karatsuba: accumulate the unreduced products, then reduce just once.
    let (mut lo, mut mid, mut hi) = (0, 0, 0);
    for i in 0..N {
        let (a, b) = (blocks[i], powers[N - i - 1]);
        let (a0, a1) = (a as u64, (a >> 64) as u64);
        let (b0, b1) = (b as u64, (b >> 64) as u64);
        lo ^= vmull_p64(a0, b0);
        hi ^= vmull_p64(a1, b1);
        mid ^= vmull_p64(a0 ^ a1, b0 ^ b1);
    }
    mid ^= lo ^ hi;
    lo ^= mid << 64;
    hi ^= mid >> 64;
    for _ in 0..2 {
        lo = lo.rotate_left(64) ^ vmull_p64(lo as u64, POLY);
    }
    hi ^ lo
}

#[cfg_attr(target_arch = "x86_64", target_feature(enable = "aes,pclmulqdq"))]
#[cfg_attr(target_arch = "aarch64", target_feature(enable = "aes"))]
fn tag<const K: usize>(keys: &[u128; K], nonce: &[u8; 12], aad: &[u8], data: &[u8]) -> [u8; 16] {
    let [h, mask] = encrypt(keys, [0, counter(nonce, 1)]);
    let h = h.swap_bytes();
    let mut powers = [0; 4];
    powers[0] = (h << 1) ^ (((POLY as u128) << 64 | 1) & 0u128.wrapping_sub(h >> 127));
    for i in 1..4 {
        powers[i] = fold([powers[i - 1]], &powers);
    }
    let mut y = 0;
    for bytes in [aad, data] {
        let (groups, rest) = bytes.as_chunks::<64>();
        for group in groups {
            let mut blocks = group.as_chunks::<16>().0.first_chunk::<4>().unwrap().map(u128::from_be_bytes);
            blocks[0] ^= y;
            y = fold(blocks, &powers);
        }
        for chunk in rest.chunks(16) {
            let mut block = [0; 16];
            block[..chunk.len()].copy_from_slice(chunk);
            y = fold([y ^ u128::from_be_bytes(block)], &powers);
        }
    }
    let lengths = ((aad.len() as u128) << 67) | (data.len() as u128) << 3;
    (fold([y ^ lengths], &powers) ^ mask.swap_bytes()).to_be_bytes()
}

pub(super) fn seal<const K: usize>(keys: &[u128; K], nonce: &[u8; 12], aad: &[u8], data: &mut [u8], out: &mut [u8; 16]) -> bool {
    if !ghash_available() || !xor(keys, nonce, data) {
        return false;
    }
    // SAFETY: the feature check covers both accelerated operations.
    *out = unsafe { tag(keys, nonce, aad, data) };
    true
}

pub(super) fn open<const K: usize>(keys: &[u128; K], nonce: &[u8; 12], aad: &[u8], data: &mut [u8], expected: &[u8; 16]) -> Option<bool> {
    if !available() {
        return None;
    }
    // SAFETY: the feature check covers both accelerated operations.
    let mac = unsafe { tag(keys, nonce, aad, data) };
    if mac.iter().zip(expected).fold(0u8, |diff, (x, y)| diff | (x ^ y)) != 0 {
        return Some(false);
    }
    // SAFETY: AES is available and the entire ciphertext was authenticated.
    unsafe { ctr(keys, nonce, data) }
    Some(true)
}

#[cfg(target_arch = "aarch64")]
#[cfg(test)]
mod tests {
    use super::xor;
    use makepad_os_net::crypto::Aes128Gcm;

    // SP 800-38D cases 3 and 4, expanded by crypto::Aes128::new in little-endian lanes.
    const KEYS: [u128; 11] = [
        0x08833067948f6a6d1c73658692e9fffe,
        0x97a62c779f251c100baa767d17d913fb,
        0xe178719276de5de5e9fb41f5e2513788,
        0xd3f4e6ad328c973f4452cadaada98b2f,
        0x9de58fe14e11694c7c9dfe7338cf34a9,
        0x6ff8f514f21d7af5bc0c13b9c091edca,
        0x1bd030547428c5408635bfb53a39ac0c,
        0xf35b96e9e88ba6bd9ca363fd1a96dc48,
        0x83e8b6f170b32018983886a5049be558,
        0xce146e414dfcd8b03d4ff8a8a5777e0d,
        0x985bcafd564fa4bc1bb37c0c26fc84a4,
    ];

    #[test]
    fn known_ciphertext_full_and_partial() {
        let nonce = [0xca, 0xfe, 0xba, 0xbe, 0xfa, 0xce, 0xdb, 0xad, 0xde, 0xca, 0xf8, 0x88];
        let plain = [
            0xd9313225f88406e5a55909c5aff5269a, 0x86a7a9531534f7da2e4c303d8a318a72,
            0x1c3c0c95956809532fcf0e2449a6b525, 0xb16aedf5aa0de657ba637b391aafd255,
        ].map(u128::to_be_bytes);
        let cipher = [
            0x42831ec2217774244b7221b784d0d49c, 0xe3aa212f2c02a4e035c17e2329aca12e,
            0x21d514b25466931c7d8f6a5aac84aa05, 0x1ba30b396a0aac973d58e091473f5985,
        ].map(u128::to_be_bytes);
        for len in [60, 64] {
            let mut data = plain;
            let block = &mut data.as_flattened_mut()[..len];
            let used = xor(&KEYS, &nonce, block);
            assert_eq!(used, std::arch::is_aarch64_feature_detected!("aes"));
            let expected = if used { &cipher } else { &plain };
            assert_eq!(block, &expected.as_flattened()[..len]);
        }
    }

    #[test]
    fn matches_portable_across_unaligned_groups_and_counter_carries() {
        let nonce = core::array::from_fn(|i| (i * 19) as u8);
        let plain: Vec<u8> = (0..16385).map(|i| (i * 37 + i / 17) as u8).collect();
        let mut sealed = Vec::new();
        Aes128Gcm::new(&KEYS[0].to_le_bytes()).seal(&nonce, &[], &plain, &mut sealed);
        for len in (0..=129).chain([4063, 4064, 4065, 4095, 4096, 4097, 16383, 16384, 16385]) {
            let mut data = vec![0xc7; len + 2];
            data[1..=len].copy_from_slice(&plain[..len]);
            let used = xor(&KEYS, &nonce, &mut data[1..=len]);
            assert_eq!(used, std::arch::is_aarch64_feature_detected!("aes"));
            let expected = if used { &sealed } else { &plain };
            assert_eq!(&data[1..=len], &expected[..len], "length {len}");
            assert_eq!((data[0], data[len + 1]), (0xc7, 0xc7));
        }
    }
}
