//! Extended cryptographic hashes and KDFs in pure integer Rust (`#![forbid(unsafe_code)]`):
//! - SHA-384 and SHA-512 (FIPS 180-4) with HMAC and HKDF-SHA384 (RFC 2104 / RFC 5869).
//! - BLAKE2s-256 and BLAKE2s-128 keyed MAC (RFC 7693), HMAC-BLAKE2s, and WireGuard KDF1/2/3.

// =============================================================================================
// SHA-384 / SHA-512 (FIPS 180-4)
// =============================================================================================

const SHA384_INIT: [u64; 8] = [
    0xcbbb9d5dc1059ed8,
    0x629a292a367cd507,
    0x9159015a3070dd17,
    0x152fecd8f70e5939,
    0x67332667ffc00b31,
    0x8eb44a8768581511,
    0xdb0c2e0d64f98fa7,
    0x47b5481dbefa4fa4,
];

const SHA512_INIT: [u64; 8] = [
    0x6a09e667f3bcc908,
    0xbb67ae8584caa73b,
    0x3c6ef372fe94f82b,
    0xa54ff53a5f1d36f1,
    0x510e527fade682d1,
    0x9b05688c2b3e6c1f,
    0x1f83d9abfb41bd6b,
    0x5be0cd19137e2179,
];

const SHA512_K: [u64; 80] = [
    0x428a2f98d728ae22, 0x7137449123ef65cd, 0xb5c0fbcfec4d3b2f, 0xe9b5dba58189dbbc,
    0x3956c25bf348b538, 0x59f111f1b605d019, 0x923f82a4af194f9b, 0xab1c5ed5da6d8118,
    0xd807aa98a3030242, 0x12835b0145706fbe, 0x243185be4ee4b28c, 0x550c7dc3d5ffb4e2,
    0x72be5d74f27b896f, 0x80deb1fe3b1696b1, 0x9bdc06a725c71235, 0xc19bf174cf692694,
    0xe49b69c19ef14ad2, 0xefbe4786384f25e3, 0x0fc19dc68b8cd5b5, 0x240ca1cc77ac9c65,
    0x2de92c6f592b0275, 0x4a7484aa6ea6e483, 0x5cb0a9dcbd41fbd4, 0x76f988da831153b5,
    0x983e5152ee66dfab, 0xa831c66d2db43210, 0xb00327c898fb213f, 0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2, 0xd5a79147930aa725, 0x06ca6351e003826f, 0x142929670a0e6e70,
    0x27b70a8546d22ffc, 0x2e1b21385c26c926, 0x4d2c6dfc5ac42aed, 0x53380d139d95b3df,
    0x650a73548baf63de, 0x766a0abb3c77b2a8, 0x81c2c92e47edaee6, 0x92722c851482353b,
    0xa2bfe8a14cf10364, 0xa81a664bbc423001, 0xc24b8b70d0f89791, 0xc76c51a30654be30,
    0xd192e819d6ef5218, 0xd69906245565a910, 0xf40e35855771202a, 0x106aa07032bbd1b8,
    0x19a4c116b8d2d0c8, 0x1e376c085141ab53, 0x2748774cdf8eeb99, 0x34b0bcb5e19b48a8,
    0x391c0cb3c5c95a63, 0x4ed8aa4ae3418acb, 0x5b9cca4f7763e373, 0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc, 0x78a5636f43172f60, 0x84c87814a1f0ab72, 0x8cc702081a6439ec,
    0x90befffa23631e28, 0xa4506cebde82bde9, 0xbef9a3f7b2c67915, 0xc67178f2e372532b,
    0xca273eceea26619c, 0xd186b8c721c0c207, 0xeada7dd6cde0eb1e, 0xf57d4f7fee6ed178,
    0x06f067aa72176fba, 0x0a637dc5a2c898a6, 0x113f9804bef90dae, 0x1b710b35131c471b,
    0x28db77f523047d84, 0x32caab7b40c72493, 0x3c9ebe0a15c9bebc, 0x431d67c49c100d4c,
    0x4cc5d4becb3e42b6, 0x597f299cfc657e2a, 0x5fcb6fab3ad6faec, 0x6c44198c4a475817,
];

#[derive(Clone)]
struct Sha512Core {
    state: [u64; 8],
    block: [u8; 128],
    in_block: usize,
    total: u128,
}

impl Sha512Core {
    fn new(init: [u64; 8]) -> Self {
        Self { state: init, block: [0; 128], in_block: 0, total: 0 }
    }

    fn update(&mut self, mut bytes: &[u8]) {
        self.total = self.total.wrapping_add(bytes.len() as u128);
        if self.in_block != 0 {
            let take = bytes.len().min(128 - self.in_block);
            self.block[self.in_block..self.in_block + take].copy_from_slice(&bytes[..take]);
            self.in_block += take;
            bytes = &bytes[take..];
            if self.in_block < 128 {
                return;
            }
            let block = self.block;
            sha512_compress(&mut self.state, &block);
            self.in_block = 0;
        }
        let mut chunks = bytes.chunks_exact(128);
        for chunk in &mut chunks {
            sha512_compress(&mut self.state, chunk.try_into().unwrap());
        }
        let rest = chunks.remainder();
        self.block[..rest.len()].copy_from_slice(rest);
        self.in_block = rest.len();
    }

    fn finish_words(mut self) -> [u64; 8] {
        let bits = self.total.wrapping_mul(8);
        let mut tail = [0u8; 256];
        tail[..self.in_block].copy_from_slice(&self.block[..self.in_block]);
        tail[self.in_block] = 0x80;
        let len = if self.in_block < 112 { 128 } else { 256 };
        tail[len - 16..len].copy_from_slice(&bits.to_be_bytes());
        for block in tail[..len].chunks_exact(128) {
            sha512_compress(&mut self.state, block.try_into().unwrap());
        }
        self.state
    }
}

fn sha512_compress(state: &mut [u64; 8], block: &[u8; 128]) {
    let mut w = [0u64; 80];
    for i in 0..16 {
        let o = i * 8;
        w[i] = u64::from_be_bytes([
            block[o], block[o + 1], block[o + 2], block[o + 3],
            block[o + 4], block[o + 5], block[o + 6], block[o + 7],
        ]);
    }
    for i in 16..80 {
        let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
        let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
        w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..80 {
        let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
        let ch = (e & f) ^ (!e & g);
        let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(SHA512_K[i]).wrapping_add(w[i]);
        let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    for (s, v) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *s = s.wrapping_add(v);
    }
}

/// SHA-384 (FIPS 180-4).
#[derive(Clone)]
pub struct Sha384(Sha512Core);

impl Default for Sha384 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha384 {
    pub fn new() -> Self {
        Self(Sha512Core::new(SHA384_INIT))
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    pub fn finish(self) -> [u8; 48] {
        let words = self.0.finish_words();
        let mut out = [0u8; 48];
        for (i, w) in words[..6].iter().enumerate() {
            out[i * 8..i * 8 + 8].copy_from_slice(&w.to_be_bytes());
        }
        out
    }
}

/// SHA-512 (FIPS 180-4).
#[derive(Clone)]
pub struct Sha512(Sha512Core);

impl Default for Sha512 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha512 {
    pub fn new() -> Self {
        Self(Sha512Core::new(SHA512_INIT))
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    pub fn finish(self) -> [u8; 64] {
        let words = self.0.finish_words();
        let mut out = [0u8; 64];
        for (i, w) in words.iter().enumerate() {
            out[i * 8..i * 8 + 8].copy_from_slice(&w.to_be_bytes());
        }
        out
    }
}

pub fn sha384(data: &[u8]) -> [u8; 48] {
    let mut h = Sha384::new();
    h.update(data);
    h.finish()
}

pub fn sha512(data: &[u8]) -> [u8; 64] {
    let mut h = Sha512::new();
    h.update(data);
    h.finish()
}

/// HMAC-SHA384 (RFC 2104, 128-byte block).
pub fn hmac_sha384(key: &[u8], parts: &[&[u8]]) -> [u8; 48] {
    let mut block = [0u8; 128];
    if key.len() > 128 {
        block[..48].copy_from_slice(&sha384(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha384::new();
    inner.update(&block.map(|b| b ^ 0x36));
    for part in parts {
        inner.update(part);
    }
    let inner = inner.finish();
    let mut outer = Sha384::new();
    outer.update(&block.map(|b| b ^ 0x5c));
    outer.update(&inner);
    outer.finish()
}

/// HMAC-SHA512 (RFC 2104, 128-byte block).
pub fn hmac_sha512(key: &[u8], parts: &[&[u8]]) -> [u8; 64] {
    let mut block = [0u8; 128];
    if key.len() > 128 {
        block[..64].copy_from_slice(&sha512(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha512::new();
    inner.update(&block.map(|b| b ^ 0x36));
    for part in parts {
        inner.update(part);
    }
    let inner = inner.finish();
    let mut outer = Sha512::new();
    outer.update(&block.map(|b| b ^ 0x5c));
    outer.update(&inner);
    outer.finish()
}

/// HKDF-Extract with SHA-384 (RFC 5869).
pub fn hkdf_extract_sha384(salt: &[u8], ikm: &[u8]) -> [u8; 48] {
    hmac_sha384(salt, &[ikm])
}

/// HKDF-Expand with SHA-384 (RFC 5869, at most 255 * 48 bytes).
pub fn hkdf_expand_sha384(prk: &[u8; 48], info: &[u8], out: &mut [u8]) {
    let mut prev = [0u8; 48];
    for (i, chunk) in out.chunks_mut(48).enumerate() {
        let counter = [(i + 1) as u8];
        let start: &[u8] = if i == 0 { &[] } else { &prev };
        prev = hmac_sha384(prk, &[start, info, &counter]);
        chunk.copy_from_slice(&prev[..chunk.len()]);
    }
}

// =============================================================================================
// BLAKE2s (RFC 7693) & WireGuard KDF1 / KDF2 / KDF3
// =============================================================================================

const BLAKE2S_IV: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
    0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const BLAKE2S_SIGMA: [[usize; 16]; 10] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
];

/// BLAKE2s (RFC 7693). Supports 32-byte digests (`new`, `new_keyed`) and 16-byte MACs
/// (`new_keyed_16`, setting parameter block `nn = 16` as WireGuard requires).
#[derive(Clone)]
pub struct Blake2s256 {
    h: [u32; 8],
    t: u64,
    buf: [u8; 64],
    buf_len: usize,
    out_len: usize,
}

impl Default for Blake2s256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Blake2s256 {
    pub fn new() -> Self {
        Self::new_with_len(&[], 32)
    }

    pub fn new_keyed(key: &[u8]) -> Self {
        Self::new_with_len(key, 32)
    }

    /// Keyed BLAKE2s with 16-byte output length (`nn = 16`) for WireGuard `MAC1`/`MAC2`.
    pub fn new_keyed_16(key: &[u8]) -> Self {
        Self::new_with_len(key, 16)
    }

    pub fn new_with_len(key: &[u8], out_len: usize) -> Self {
        assert!((1..=32).contains(&out_len), "BLAKE2s out_len must be 1..=32");
        assert!(key.len() <= 32, "BLAKE2s key must be <= 32 bytes");
        let mut h = BLAKE2S_IV;
        h[0] ^= 0x0101_0000 ^ ((key.len() as u32) << 8) ^ (out_len as u32);
        let mut buf = [0u8; 64];
        let buf_len = if key.is_empty() {
            0
        } else {
            buf[..key.len()].copy_from_slice(key);
            64
        };
        Self { h, t: 0, buf, buf_len, out_len }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            if self.buf_len == 64 {
                self.t = self.t.wrapping_add(64);
                let block = self.buf;
                blake2s_compress(&mut self.h, &block, self.t, false);
                self.buf_len = 0;
            }
            let take = data.len().min(64 - self.buf_len);
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
        }
    }

    fn finish_words(mut self) -> [u32; 8] {
        self.t = self.t.wrapping_add(self.buf_len as u64);
        self.buf[self.buf_len..].fill(0);
        let block = self.buf;
        blake2s_compress(&mut self.h, &block, self.t, true);
        self.h
    }

    pub fn finalize(self) -> [u8; 32] {
        let h = self.finish_words();
        let mut out = [0u8; 32];
        for (i, w) in h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    pub fn finalize_16(self) -> [u8; 16] {
        let _ = self.out_len;
        let h = self.finish_words();
        let mut out = [0u8; 16];
        for (i, w) in h[..4].iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }
}

#[inline(always)]
fn blake2s_g(v: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, x: u32, y: u32) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(12);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(8);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(7);
}

fn blake2s_compress(h: &mut [u32; 8], block: &[u8; 64], t: u64, last: bool) {
    let mut m = [0u32; 16];
    for i in 0..16 {
        let o = i * 4;
        m[i] = u32::from_le_bytes([block[o], block[o + 1], block[o + 2], block[o + 3]]);
    }
    let mut v = [0u32; 16];
    v[..8].copy_from_slice(h);
    v[8..16].copy_from_slice(&BLAKE2S_IV);
    v[12] ^= t as u32;
    v[13] ^= (t >> 32) as u32;
    if last {
        v[14] = !v[14];
    }
    for s in &BLAKE2S_SIGMA {
        blake2s_g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
        blake2s_g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
        blake2s_g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
        blake2s_g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
        blake2s_g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
        blake2s_g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
        blake2s_g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
        blake2s_g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
    }
    for i in 0..8 {
        h[i] ^= v[i] ^ v[i + 8];
    }
}

pub fn blake2s_256(data: &[u8]) -> [u8; 32] {
    let mut h = Blake2s256::new();
    h.update(data);
    h.finalize()
}

pub fn blake2s_256_parts(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Blake2s256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize()
}

/// WireGuard `MAC(key, input)` = `BLAKE2s(key, input, 16)`.
pub fn blake2s_mac16(key: &[u8], parts: &[&[u8]]) -> [u8; 16] {
    let mut h = Blake2s256::new_keyed_16(key);
    for p in parts {
        h.update(p);
    }
    h.finalize_16()
}

/// HMAC-BLAKE2s-256 (RFC 2104, 64-byte block).
pub fn hmac_blake2s(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&blake2s_256(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Blake2s256::new();
    inner.update(&block.map(|b| b ^ 0x36));
    for part in parts {
        inner.update(part);
    }
    let inner = inner.finalize();
    let mut outer = Blake2s256::new();
    outer.update(&block.map(|b| b ^ 0x5c));
    outer.update(&inner);
    outer.finalize()
}

/// WireGuard `KDF1(key, input)`.
pub fn kdf1(key: &[u8; 32], input: &[u8]) -> [u8; 32] {
    let t0 = hmac_blake2s(key, &[input]);
    hmac_blake2s(&t0, &[&[0x01]])
}

/// WireGuard `KDF2(key, input)`.
pub fn kdf2(key: &[u8; 32], input: &[u8]) -> ([u8; 32], [u8; 32]) {
    let t0 = hmac_blake2s(key, &[input]);
    let t1 = hmac_blake2s(&t0, &[&[0x01]]);
    let t2 = hmac_blake2s(&t0, &[&t1, &[0x02]]);
    (t1, t2)
}

/// WireGuard `KDF3(key, input)`.
pub fn kdf3(key: &[u8; 32], input: &[u8]) -> ([u8; 32], [u8; 32], [u8; 32]) {
    let t0 = hmac_blake2s(key, &[input]);
    let t1 = hmac_blake2s(&t0, &[&[0x01]]);
    let t2 = hmac_blake2s(&t0, &[&t1, &[0x02]]);
    let t3 = hmac_blake2s(&t0, &[&t2, &[0x03]]);
    (t1, t2, t3)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex<const N: usize>(s: &str) -> [u8; N] {
        let b: Vec<u8> = s.bytes().filter(|c| !c.is_ascii_whitespace()).collect();
        assert_eq!(b.len(), N * 2);
        core::array::from_fn(|i| u8::from_str_radix(core::str::from_utf8(&b[2 * i..2 * i + 2]).unwrap(), 16).unwrap())
    }

    #[test]
    fn hash_ext_kat_sha384_sha512_blake2s() {
        // FIPS 180-4 SHA-384 of "abc" and empty string.
        assert_eq!(
            sha384(b"abc"),
            hex::<48>("cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7")
        );
        assert_eq!(
            sha384(b""),
            hex::<48>("38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b")
        );
        // FIPS 180-4 SHA-384 two-block message.
        let msg2 = b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu";
        assert_eq!(
            sha384(msg2),
            hex::<48>("09330c33f71147e83d192fc782cd1b4753111b173b3b05d22fa08086e3b0f712fcc7c71a557e2db966c3e9fa91746039")
        );
        // Incremental SHA-384.
        let mut inc = Sha384::new();
        inc.update(&msg2[..17]);
        inc.update(&msg2[17..100]);
        inc.update(&msg2[100..]);
        assert_eq!(inc.finish(), sha384(msg2));

        // FIPS 180-4 SHA-512 of "abc" and two-block message.
        assert_eq!(
            sha512(b"abc"),
            hex::<64>("ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f")
        );
        assert_eq!(
            sha512(msg2),
            hex::<64>("8e959b75dae313da8cf4f72814fc143f8f7779c6eb9f7fa17299aeadb6889018501d289e4900f7e4331b99dec4b5433ac7d329eeb6dd26545e96e55b874be909")
        );

        // RFC 4231 Test Case 1 for HMAC-SHA384 and HMAC-SHA512.
        assert_eq!(
            hmac_sha384(&[0x0b; 20], &[b"Hi There"]),
            hex::<48>("afd03944d84895626b0825f4ab46907f15f9dadbe4101ec682aa034c7cebc59cfaea9ea9076ede7f4af152e8b2fa9cb6")
        );
        assert_eq!(
            hmac_sha512(&[0x0b; 20], &[b"Hi There"]),
            hex::<64>("87aa7cdea5ef619d4ff0b4241a1d6cb02379f4e2ce4ec2787ad0b30545e17cdedaa833b7d6b8a702038b274eaea3f4e4be9d914eeb61f1702e696c203a126854")
        );

        // RFC 7693 Appendix B: BLAKE2s-256 of "abc" and empty string.
        assert_eq!(
            blake2s_256(b"abc"),
            hex::<32>("508c5e8c327c14e2e1a72ba34eeb452f37458b209ed63a294d999b4c86675982")
        );
        assert_eq!(
            blake2s_256(b""),
            hex::<32>("69217a3079908094e11121d042354a7c1f55b6482ca1a51e1b250dfd1ed0eef9")
        );
        // Official BLAKE2s-256 keyed KAT (key = 00..1f, msg = empty & msg = 00).
        let key: [u8; 32] = core::array::from_fn(|i| i as u8);
        let h_empty = Blake2s256::new_keyed(&key).finalize();
        assert_eq!(h_empty, hex::<32>("48a8997da407876b3d79c0d92325ad3b89cbb754d86ab71aee047ad345fd2c49"));
        let mut h_one = Blake2s256::new_keyed(&key);
        h_one.update(&[0x00]);
        assert_eq!(h_one.finalize(), hex::<32>("40d15fee7c328830166ac3f918650f807e7e01e177258cdc0a39b11f598066f1"));
        // Keyed BLAKE2s-128 (nn = 16) differs from truncated 32-byte digest.
        let mac16 = blake2s_mac16(&key, &[b"abc"]);
        let mut h32 = Blake2s256::new_keyed(&key);
        h32.update(b"abc");
        assert_ne!(&mac16[..], &h32.finalize()[..16]);
        // WireGuard initial chaining key = BLAKE2s("Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s")
        assert_eq!(
            blake2s_256(b"Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s"),
            hex::<32>("60e26daef327efc02ec335e2a025d2d016eb4206f87277f52d38d1988b78cd36")
        );
    }
}
