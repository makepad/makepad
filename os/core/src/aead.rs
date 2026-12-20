//! Detached-tag vault ciphers. A 24-byte nonce must be unique for each use of a key.
//! Opening authenticates the ciphertext before decryption and clears the buffer on failure.
#![deny(unsafe_code)]

use crate::kdf::hkdf_sha256;
use core::sync::atomic::{compiler_fence, AtomicU32, AtomicU64, AtomicU8, Ordering};

pub fn wipe_bytes(bytes: &mut [u8]) {
    for b in bytes {
        AtomicU8::from_mut(b).store(0, Ordering::Release);
    }
    compiler_fence(Ordering::SeqCst);
}

pub(crate) fn wipe_words(words: &mut [u32]) {
    for w in words {
        AtomicU32::from_mut(w).store(0, Ordering::Release);
    }
    compiler_fence(Ordering::SeqCst);
}

pub struct SecretKey {
    words: [AtomicU64; 4],
}

impl SecretKey {
    pub fn from_bytes(mut b: [u8; 32]) -> Self {
        let chunks = b.as_chunks::<8>().0;
        let words = core::array::from_fn(|i| AtomicU64::new(u64::from_le_bytes(chunks[i])));
        wipe_bytes(&mut b);
        Self { words }
    }

    /// The caller owns and clears the returned copy.
    pub fn to_bytes(&self) -> [u8; 32] {
        let mut out = [0; 32];
        for (dst, w) in out.chunks_exact_mut(8).zip(&self.words) {
            dst.copy_from_slice(&w.load(Ordering::Acquire).to_le_bytes());
        }
        out
    }

    pub fn zeroize(&self) {
        for w in &self.words {
            w.store(0, Ordering::Release);
        }
        compiler_fence(Ordering::SeqCst);
    }
}

impl Drop for SecretKey {
    fn drop(&mut self) {
        self.zeroize();
    }
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0;
    for (a, b) in a.iter().zip(b) {
        diff |= core::hint::black_box(*a ^ *b);
    }
    diff == 0
}

fn quarter(v: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    v[a] = v[a].wrapping_add(v[b]);
    v[d] = (v[d] ^ v[a]).rotate_left(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_left(12);
    v[a] = v[a].wrapping_add(v[b]);
    v[d] = (v[d] ^ v[a]).rotate_left(8);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_left(7);
}

fn rounds(v: &mut [u32; 16]) {
    for _ in 0..10 {
        for i in 0..4 {
            quarter(v, i, 4 + i, 8 + i, 12 + i);
        }
        for i in 0..4 {
            quarter(v, i, 4 + (i + 1) % 4, 8 + (i + 2) % 4, 12 + (i + 3) % 4);
        }
    }
}

fn chacha_state(key: &[u8; 32], tail: &[u8; 16]) -> [u32; 16] {
    let mut state = [0; 16];
    for (dst, src) in
        state.iter_mut().zip([b"expand 32-byte k".as_slice(), key, tail].into_iter().flat_map(|b| b.as_chunks::<4>().0))
    {
        *dst = u32::from_le_bytes(*src);
    }
    state
}

struct ChaCha([u32; 16]);

impl ChaCha {
    fn new(key: &[u8; 32], nonce: &[u8; 12]) -> Self {
        let mut tail = [0; 16];
        tail[4..].copy_from_slice(nonce);
        Self(chacha_state(key, &tail))
    }

    fn extended(key: &[u8; 32], nonce: &[u8; 24]) -> Self {
        let mut h = chacha_state(key, nonce[..16].try_into().unwrap());
        rounds(&mut h);
        let mut subkey = [0; 32];
        for (dst, i) in subkey.chunks_exact_mut(4).zip([0, 1, 2, 3, 12, 13, 14, 15]) {
            dst.copy_from_slice(&h[i].to_le_bytes());
        }
        let mut iv = [0; 12];
        iv[4..].copy_from_slice(&nonce[16..]);
        let cipher = Self::new(&subkey, &iv);
        wipe_bytes(&mut subkey);
        wipe_words(&mut h);
        cipher
    }

    fn block(&self, counter: u32) -> [u8; 64] {
        let mut state = self.0;
        state[12] = counter;
        rounds(&mut state);
        let mut bytes = [0; 64];
        for (i, dst) in bytes.chunks_exact_mut(4).enumerate() {
            let input = if i == 12 { counter } else { self.0[i] };
            dst.copy_from_slice(&state[i].wrapping_add(input).to_le_bytes());
        }
        wipe_words(&mut state);
        bytes
    }
}

impl Drop for ChaCha {
    fn drop(&mut self) {
        wipe_words(&mut self.0);
    }
}

/// One IETF ChaCha20 block. The caller clears the returned keystream.
pub(crate) fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    ChaCha::new(key, nonce).block(counter)
}

// Feed a logical byte string in padded blocks. Boundaries between AAD fields
// never introduce padding. Only the end of the concatenation is padded.
fn padded(parts: &[&[u8]], mut absorb: impl FnMut([u8; 16])) -> u64 {
    let mut buffer = [0; 16];
    let mut used = 0;
    let mut len = 0u64;
    for part in parts {
        let mut bytes = *part;
        len = len.checked_add(bytes.len() as u64).unwrap();
        if used != 0 {
            let n = bytes.len().min(16 - used);
            buffer[used..used + n].copy_from_slice(&bytes[..n]);
            used += n;
            bytes = &bytes[n..];
            if used < 16 {
                continue;
            }
            absorb(buffer);
        }
        let (blocks, tail) = bytes.as_chunks::<16>();
        for block in blocks {
            absorb(*block);
        }
        used = tail.len();
        buffer[..used].copy_from_slice(tail);
    }
    if used != 0 {
        buffer[used..].fill(0);
        absorb(buffer);
    }
    len
}

// Radix 2^26. Multiplying two limbs fits u64 even after the five folded terms.
struct Poly1305 {
    r: [u64; 5],
    h: [u64; 5],
    s: [u8; 16],
}

const MASK: u64 = (1 << 26) - 1;

impl Poly1305 {
    fn new(key: &[u8; 32]) -> Self {
        let r = u128::from_le_bytes(key[..16].try_into().unwrap()) & 0x0ffffffc0ffffffc0ffffffc0fffffff;
        Self { r: core::array::from_fn(|i| (r >> (26 * i)) as u64 & MASK), h: [0; 5], s: key[16..].try_into().unwrap() }
    }

    fn block(&mut self, data: [u8; 16]) {
        let n = u128::from_le_bytes(data);
        for (i, h) in self.h.iter_mut().enumerate() {
            *h += (n >> (26 * i)) as u64 & MASK;
        }
        self.h[4] += 1 << 24;
        let mut product = [0; 5];
        for (i, p) in product.iter_mut().enumerate() {
            for j in 0..5 {
                // 2^130 == 5 (mod 2^130-5). All indices depend only on limb positions.
                *p += self.h[j] * self.r[(5 + i - j) % 5] * if j > i { 5 } else { 1 };
            }
        }
        let mut carry = 0;
        for (h, p) in self.h.iter_mut().zip(product) {
            let v = p + carry;
            *h = v & MASK;
            carry = v >> 26;
        }
        self.h[0] += 5 * carry;
        self.h[1] += self.h[0] >> 26;
        self.h[0] &= MASK;
    }

    fn finish(mut self) -> [u8; 16] {
        for i in 1..4 {
            self.h[i + 1] += self.h[i] >> 26;
            self.h[i] &= MASK;
        }
        self.h[0] += 5 * (self.h[4] >> 26);
        self.h[4] &= MASK;
        self.h[1] += self.h[0] >> 26;
        self.h[0] &= MASK;
        // h+5 carries out of bit 129 exactly when h >= p.
        let mut carry = 5;
        let mut reduced = [0; 5];
        for (r, &h) in reduced.iter_mut().zip(&self.h) {
            let v = h + carry;
            *r = v & MASK;
            carry = v >> 26;
        }
        let mask = 0u64.wrapping_sub(carry);
        let mut value = 0u128;
        for (i, (&h, r)) in self.h.iter().zip(reduced).enumerate() {
            value |= u128::from((h & !mask) | (r & mask)) << (26 * i);
        }
        value.wrapping_add(u128::from_le_bytes(self.s)).to_le_bytes()
    }
}

impl Drop for Poly1305 {
    fn drop(&mut self) {
        for w in self.r.iter_mut().chain(&mut self.h) {
            AtomicU64::from_mut(w).store(0, Ordering::Release);
        }
        wipe_bytes(&mut self.s);
    }
}

// Byte-parallel AES field operations shared in design with the network core.
/// `byte` in every lane.
const fn lanes(byte: u8) -> u128 {
    byte as u128 * 0x0101_0101_0101_0101_0101_0101_0101_0101
}

const ONES: u128 = lanes(0x01);
const LOW7: u128 = lanes(0x7f);

/// 0xff in each lane whose low bit is set, 0 elsewhere (`x` holds 0 or 1 per lane).
#[inline]
fn lane_mask(x: u128) -> u128 {
    (x << 8).wrapping_sub(x)
}

/// Multiplication by x in GF(2^8) (AES's polynomial), per lane.
#[inline]
fn xtime(a: u128) -> u128 {
    let hi = (a >> 7) & ONES;
    ((a & LOW7) << 1) ^ (hi << 4) ^ (hi << 3) ^ (hi << 1) ^ hi
}

/// Multiplication in GF(2^8), per lane: eight fixed steps, masks for the bits of `b`.
#[inline]
fn gf_mul(mut a: u128, mut b: u128) -> u128 {
    let mut p = 0;
    for _ in 0..8 {
        p ^= a & lane_mask(b & ONES);
        a = xtime(a);
        b = (b >> 1) & LOW7;
    }
    p
}

/// Rotation left by `n` bits inside each byte lane.
#[inline]
fn rotl_lanes(x: u128, n: u32) -> u128 {
    ((x << n) & lanes(0xffu8 << n)) | ((x >> (8 - n)) & lanes(0xffu8 >> (8 - n)))
}

/// The S-box on every lane: the inverse x^254 (0 for 0), then the affine map.
fn sub_bytes(x: u128) -> u128 {
    let x2 = gf_mul(x, x);
    let x3 = gf_mul(x2, x);
    let x6 = gf_mul(x3, x3);
    let x12 = gf_mul(x6, x6);
    let x15 = gf_mul(x12, x3);
    let x30 = gf_mul(x15, x15);
    let x60 = gf_mul(x30, x30);
    let x120 = gf_mul(x60, x60);
    let x240 = gf_mul(x120, x120);
    let x252 = gf_mul(x240, x12);
    let inv = gf_mul(x252, x2);
    inv ^ rotl_lanes(inv, 1) ^ rotl_lanes(inv, 2) ^ rotl_lanes(inv, 3) ^ rotl_lanes(inv, 4) ^ lanes(0x63)
}

/// The state's byte `i` is lane `i` (column `i / 4`, row `i % 4`).
fn shift_rows(x: u128) -> u128 {
    let b = x.to_le_bytes();
    let mut out = [0u8; 16];
    for c in 0..4 {
        for r in 0..4 {
            out[c * 4 + r] = b[((c + r) % 4) * 4 + r];
        }
    }
    u128::from_le_bytes(out)
}

/// `word` in every 32-bit lane.
const fn lanes32(word: u32) -> u128 {
    word as u128 * 0x0000_0001_0000_0001_0000_0001_0000_0001
}

/// Rotation right by `s` bits (8, 16 or 24) inside each 32-bit lane: a column's row r + s/8
/// moves into row r.
#[inline]
fn rotr_columns(v: u128, s: u32) -> u128 {
    ((v >> s) & lanes32(u32::MAX >> s)) | ((v << (32 - s)) & lanes32(u32::MAX << (32 - s)))
}

/// Each column (a 32-bit lane, row r in byte r) times the MixColumns matrix:
/// 2 a_r + 3 a_{r+1} + a_{r+2} + a_{r+3} = 2 (a_r + a_{r+1}) + a_{r+1} + a_{r+2} + a_{r+3}.
fn mix_columns(x: u128) -> u128 {
    let r1 = rotr_columns(x, 8);
    let r2 = rotr_columns(x, 16);
    let r3 = rotr_columns(x, 24);
    xtime(x ^ r1) ^ r1 ^ r2 ^ r3
}

/// One AES-128 block (FIPS-197), for protocols built on the bare cipher (Bluetooth LE SMP's
/// `e`, `c1` and `s1`). Bytes in FIPS order: `key[0]` and `block[0]` are the first bytes of the
/// key and input. Constant time: the same byte-parallel S-box, rows and columns as the AES-GCM
/// record cipher, no tables; the expanded key is wiped before returning.
pub fn aes128_encrypt_block(key: &[u8; 16], block: [u8; 16]) -> [u8; 16] {
    let mut words = [0u32; 44];
    for (w, b) in words.iter_mut().zip(key.as_chunks::<4>().0) {
        *w = u32::from_le_bytes(*b);
    }
    let mut rcon = 1u8;
    for i in 4..44 {
        let mut t = words[i - 1];
        if i % 4 == 0 {
            t = sub_bytes(u128::from(t.rotate_right(8))) as u32 ^ u32::from(rcon);
            rcon = xtime(u128::from(rcon)) as u8;
        }
        words[i] = words[i - 4] ^ t;
    }
    let round_key = |words: &[u32; 44], r: usize| {
        (0..4).fold(0u128, |k, c| k | u128::from(words[4 * r + c]) << (32 * c))
    };
    let mut x = u128::from_le_bytes(block) ^ round_key(&words, 0);
    for r in 1..10 {
        x = mix_columns(shift_rows(sub_bytes(x))) ^ round_key(&words, r);
    }
    let out = (shift_rows(sub_bytes(x)) ^ round_key(&words, 10)).to_le_bytes();
    for w in &mut words {
        AtomicU32::from_mut(w).store(0, Ordering::Release);
    }
    out
}

/// SP 800-38D, Algorithm 1. The most significant bit is the coefficient of x^0.
fn ghash_mul(mut x: u128, mut v: u128) -> u128 {
    const R: u128 = 0xe1 << 120;
    let mut product = 0;
    for _ in 0..128 {
        product ^= v & 0u128.wrapping_sub(x >> 127);
        x <<= 1;
        v = (v >> 1) ^ (R & 0u128.wrapping_sub(v & 1));
    }
    product
}

struct Gcm {
    keys: [[u8; 16]; 15],
    iv: [u8; 12],
}

impl Gcm {
    fn new(key: &[u8; 32], iv: [u8; 12]) -> Self {
        let mut words = [0u32; 60];
        for (w, b) in words.iter_mut().zip(key.as_chunks::<4>().0) {
            *w = u32::from_le_bytes(*b);
        }
        let mut rcon = 1u8;
        for i in 8..60 {
            let mut t = words[i - 1];
            if i % 8 == 0 {
                t = sub_bytes(u128::from(t.rotate_right(8))) as u32 ^ u32::from(rcon);
                rcon = xtime(u128::from(rcon)) as u8;
            } else if i % 8 == 4 {
                t = sub_bytes(u128::from(t)) as u32;
            }
            words[i] = words[i - 8] ^ t;
        }
        let mut keys = [[0; 16]; 15];
        for (dst, w) in keys.as_flattened_mut().chunks_exact_mut(4).zip(&mut words) {
            dst.copy_from_slice(&w.to_le_bytes());
            AtomicU32::from_mut(w).store(0, Ordering::Release);
        }
        Self { keys, iv }
    }

    fn extended(key: &[u8; 32], salt: &[u8; 24]) -> Self {
        let mut material = [0; 44];
        hkdf_sha256(salt, key, b"MKPVLT1/aes256-gcm", &mut material);
        let gcm = Self::new(material[..32].try_into().unwrap(), material[32..].try_into().unwrap());
        wipe_bytes(&mut material);
        gcm
    }

    fn encrypt(&self, block: [u8; 16]) -> [u8; 16] {
        let mut x = u128::from_le_bytes(block) ^ u128::from_le_bytes(self.keys[0]);
        for key in &self.keys[1..14] {
            x = mix_columns(shift_rows(sub_bytes(x))) ^ u128::from_le_bytes(*key);
        }
        (shift_rows(sub_bytes(x)) ^ u128::from_le_bytes(self.keys[14])).to_le_bytes()
    }

    fn counter(&self, n: u32) -> [u8; 16] {
        let mut block = [0; 16];
        block[..12].copy_from_slice(&self.iv);
        block[12..].copy_from_slice(&n.to_be_bytes());
        self.encrypt(block)
    }
}

impl Drop for Gcm {
    fn drop(&mut self) {
        wipe_bytes(self.keys.as_flattened_mut());
    }
}

pub(crate) struct RecordCipher(Engine);
enum Engine {
    ChaCha(ChaCha),
    Aes(Gcm),
}

impl RecordCipher {
    pub(crate) fn xchacha(key: &[u8; 32], nonce: &[u8; 24]) -> Self {
        Self(Engine::ChaCha(ChaCha::extended(key, nonce)))
    }
    pub(crate) fn aes(key: &[u8; 32], nonce: &[u8; 24]) -> Self {
        Self(Engine::Aes(Gcm::extended(key, nonce)))
    }

    fn crypt(&self, buf: &mut [u8]) {
        match &self.0 {
            Engine::ChaCha(c) => {
                assert!(buf.len().div_ceil(64) <= u32::MAX as usize);
                for (i, chunk) in buf.chunks_mut(64).enumerate() {
                    let mut pad = c.block(1 + i as u32);
                    for (b, k) in chunk.iter_mut().zip(&pad) {
                        *b ^= k;
                    }
                    wipe_bytes(&mut pad);
                }
            }
            Engine::Aes(c) => {
                assert!(buf.len().div_ceil(16) < u32::MAX as usize);
                for (i, chunk) in buf.chunks_mut(16).enumerate() {
                    let mut pad = c.counter(2 + i as u32);
                    for (b, k) in chunk.iter_mut().zip(&pad) {
                        *b ^= k;
                    }
                    wipe_bytes(&mut pad);
                }
            }
        }
    }

    fn tag(&self, aad: &[&[u8]], ct: &[u8]) -> [u8; 16] {
        match &self.0 {
            Engine::ChaCha(c) => {
                let mut key = c.block(0);
                let mut mac = Poly1305::new(key[..32].try_into().unwrap());
                wipe_bytes(&mut key);
                let a = padded(aad, |b| mac.block(b));
                let n = padded(&[ct], |b| mac.block(b));
                let lengths = u128::from(a) | (u128::from(n) << 64);
                mac.block(lengths.to_le_bytes());
                mac.finish()
            }
            Engine::Aes(c) => {
                let h = u128::from_be_bytes(c.encrypt([0; 16]));
                let mut hash = 0;
                let mut block = |b| hash = ghash_mul(hash ^ u128::from_be_bytes(b), h);
                let a = padded(aad, &mut block).checked_mul(8).unwrap();
                let n = padded(&[ct], &mut block).checked_mul(8).unwrap();
                block(((u128::from(a) << 64) | u128::from(n)).to_be_bytes());
                (hash ^ u128::from_be_bytes(c.counter(1))).to_be_bytes()
            }
        }
    }

    pub(crate) fn seal(&self, aad: &[&[u8]], buf: &mut [u8]) -> [u8; 16] {
        self.crypt(buf);
        self.tag(aad, buf)
    }
    pub(crate) fn open(&self, aad: &[&[u8]], buf: &mut [u8], tag: &[u8; 16]) -> bool {
        if constant_time_eq(&self.tag(aad, buf), tag) {
            self.crypt(buf);
            true
        } else {
            wipe_bytes(buf);
            false
        }
    }
}

pub fn xchacha20_poly1305_seal_in_place(key: &[u8; 32], nonce: &[u8; 24], aad: &[u8], buf: &mut [u8]) -> [u8; 16] {
    RecordCipher::xchacha(key, nonce).seal(&[aad], buf)
}
pub fn xchacha20_poly1305_open_in_place(
    key: &[u8; 32],
    nonce: &[u8; 24],
    aad: &[u8],
    buf: &mut [u8],
    tag: &[u8; 16],
) -> bool {
    RecordCipher::xchacha(key, nonce).open(&[aad], buf, tag)
}
pub fn aes256_gcm_seal_in_place(key: &[u8; 32], nonce: &[u8; 24], aad: &[u8], buf: &mut [u8]) -> [u8; 16] {
    RecordCipher::aes(key, nonce).seal(&[aad], buf)
}
pub fn aes256_gcm_open_in_place(key: &[u8; 32], nonce: &[u8; 24], aad: &[u8], buf: &mut [u8], tag: &[u8; 16]) -> bool {
    RecordCipher::aes(key, nonce).open(&[aad], buf, tag)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    pub(crate) fn hex<const N: usize>(text: &str) -> [u8; N] {
        assert_eq!(text.len(), 2 * N);
        core::array::from_fn(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap())
    }

    #[test]
    fn aes128_fips197_appendix_b_test_vector() {
        // FIPS-197 Appendix B (the cipher example) and Appendix C.1 (the AES-128 example).
        let key = hex("2b7e151628aed2a6abf7158809cf4f3c");
        assert_eq!(aes128_encrypt_block(&key, hex("3243f6a8885a308d313198a2e0370734")), hex("3925841d02dc09fbdc118597196a0b32"));
        let key = hex("000102030405060708090a0b0c0d0e0f");
        assert_eq!(aes128_encrypt_block(&key, hex("00112233445566778899aabbccddeeff")), hex("69c4e0d86a7b0430d8cdb78070b4c55a"));
    }

    #[test]
    fn aead_xchacha20_and_aes256gcm_kat_and_zero_on_fail() {
        let key = core::array::from_fn(|i| 0x80 + i as u8);
        let nonce = core::array::from_fn(|i| 0x40 + i as u8);
        let mut iv = [0; 12];
        iv[0] = 7;
        iv[4..].copy_from_slice(&nonce[..8]);
        let aad = hex::<12>("50515253c0c1c2c3c4c5c6c7");
        let plain = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        for (cipher, ct, tag) in
            [
                (
                    RecordCipher(Engine::ChaCha(ChaCha::new(&key, &iv))),
                    hex::<114>(concat!(
                "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d63dbea45e8ca9671282fafb69da92728b",
                "1a71de0a9e060b2905d6a5b67ecd3b3692ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc",
                "3ff4def08e4b7a9de576d26586cec64b6116")),
                    hex("1ae10b594f09e26a7e902ecbd0600691"),
                ),
                (
                    RecordCipher::xchacha(&key, &nonce),
                    hex(concat!(
                "bd6d179d3e83d43b9576579493c0e939572a1700252bfaccbed2902c21396cbb731c7f1b0b4aa6440bf3a82f4eda7e39",
                "ae64c6708c54c216cb96b72e1213b4522f8c9ba40db5d945b11b69b982c1bb9e3f3fac2bc369488f76b2383565d3fff9",
                "21f9664c97637da9768812f615c68b13b52e")),
                    hex("c0875924c1c7987947deafd8780acf49"),
                ),
            ]
        {
            let mut buf = *plain;
            assert_eq!(cipher.seal(&[&aad[..5], &aad[5..]], &mut buf), tag);
            assert_eq!(buf, ct);
            assert!(cipher.open(&[&aad], &mut buf, &tag));
            assert_eq!(&buf, plain);
        }
        let gcm = RecordCipher(Engine::Aes(Gcm::new(&[0; 32], [0; 12])));
        let mut block = [0; 16];
        assert_eq!(gcm.seal(&[], &mut block), hex("d0d1c8a799996bf0265b98b5d48ab919"));
        assert_eq!(block, hex("cea7403d4d606b6e074ec5d3baf39d18"));
        let aes_key = hex("feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308");
        let gcm = RecordCipher(Engine::Aes(Gcm::new(&aes_key, hex("cafebabefacedbaddecaf888"))));
        let associated = hex::<20>("feedfacedeadbeeffeedfacedeadbeefabaddad2");
        let mut message = hex::<60>(concat!(
            "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a72",
            "1c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39"
        ));
        assert_eq!(
            gcm.seal(&[&associated[..7], &associated[7..]], &mut message),
            hex("76fc6ece0f4e1768cddf8853bb2d551b")
        );
        assert_eq!(
            message,
            hex(concat!(
                "522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa",
                "8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662"
            ))
        );
        for cipher in [RecordCipher::aes(&key, &nonce), RecordCipher::xchacha(&key, &nonce)] {
            let mut buf = *plain;
            let mut tag = cipher.seal(&[&aad], &mut buf);
            tag[15] ^= 1;
            assert!(!cipher.open(&[&aad], &mut buf, &tag));
            assert_eq!(buf, [0; 114]);
        }
    }
}
