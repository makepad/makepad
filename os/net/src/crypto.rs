//! Safe integer TLS cryptography with optional native AES-128-GCM record callbacks.
//!
//! - SHA-256, HMAC-SHA256, HKDF (RFC 5869); SHA-256 and HMAC ported from
//!   `platform/network/src/digest.rs` and `p2p/seal.rs`.
//! - AES-128 (FIPS 197) and AES-128-GCM (SP 800-38D). The S-box is computed, not looked up:
//!   the inverse in GF(2^8) as x^254, for all sixteen bytes of the state at once in the lanes of
//!   a `u128`, so no memory access depends on a secret. GHASH uses four-bit windows
//!   with constant-time selection.
//! - X25519 (RFC 7748): Montgomery ladder with a constant-time swap, 51-bit limbs.
//! - P-256: the Montgomery arithmetic of `platform/network/src/p256_verify.rs` made
//!   constant-time (masked reductions), complete projective addition (Renes, Costello and
//!   Batina, a = -3) and a ladder with a constant-time swap for every scalar multiplication;
//!   ECDH, RFC 6979 deterministic ECDSA signing, verification.
//! - The DER of a self-signed P-256 certificate (with the fleet identity extension), and the
//!   leaf parser TLS needs; ported from `platform/network/src/tls.rs`'s `der` module.
//!
//! Costs on one core: a P-256 scalar multiplication is 512 complete additions (about 7000
//! field multiplications); X25519 255 ladder steps; AES-128 about 15k integer operations
//! per block.

#[cfg(feature = "std")]
use crate::tls13::TlsError;
use alloc::{format, vec::Vec};

// =============================================================================================
// SHA-256, HMAC, HKDF
// =============================================================================================

const SHA256_INIT: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7,
    0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147,
    0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
    0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
    0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// SHA-256 (FIPS 180-4). `Clone` gives a transcript hash's value so far without ending it.
#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    block: [u8; 64],
    in_block: usize,
    total: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Self { state: SHA256_INIT, block: [0; 64], in_block: 0, total: 0 }
    }

    pub fn update(&mut self, mut bytes: &[u8]) {
        self.total = self.total.wrapping_add(bytes.len() as u64);
        if self.in_block != 0 {
            let take = bytes.len().min(64 - self.in_block);
            self.block[self.in_block..self.in_block + take].copy_from_slice(&bytes[..take]);
            self.in_block += take;
            bytes = &bytes[take..];
            if self.in_block < 64 {
                return;
            }
            let block = self.block;
            compress(&mut self.state, &block);
            self.in_block = 0;
        }
        let mut chunks = bytes.chunks_exact(64);
        for chunk in &mut chunks {
            compress(&mut self.state, chunk.try_into().unwrap());
        }
        let rest = chunks.remainder();
        self.block[..rest.len()].copy_from_slice(rest);
        self.in_block = rest.len();
    }

    pub fn finish(mut self) -> [u8; 32] {
        let bits = self.total.wrapping_mul(8);
        let mut tail = [0u8; 128];
        tail[..self.in_block].copy_from_slice(&self.block[..self.in_block]);
        tail[self.in_block] = 0x80;
        let len = if self.in_block < 56 { 64 } else { 128 };
        tail[len - 8..len].copy_from_slice(&bits.to_be_bytes());
        for block in tail[..len].chunks_exact(64) {
            compress(&mut self.state, block.try_into().unwrap());
        }
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ (!e & g);
        let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(SHA256_K[i]).wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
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

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finish()
}

/// HMAC-SHA256 (RFC 2104) over the parts, in order, as one message.
pub fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&sha256(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(&block.map(|b| b ^ 0x36));
    for part in parts {
        inner.update(part);
    }
    let inner = inner.finish();
    let mut outer = Sha256::new();
    outer.update(&block.map(|b| b ^ 0x5c));
    outer.update(&inner);
    outer.finish()
}

/// HKDF-Extract (RFC 5869).
pub fn hkdf_extract(salt: &[u8], ikm: &[u8]) -> [u8; 32] {
    hmac_sha256(salt, &[ikm])
}

/// HKDF-Expand (RFC 5869) into `out` (at most 255 * 32 bytes).
pub fn hkdf_expand(prk: &[u8; 32], info: &[u8], out: &mut [u8]) {
    let mut previous = [0u8; 32];
    for (i, chunk) in out.chunks_mut(32).enumerate() {
        let counter = [(i + 1) as u8];
        let start: &[u8] = if i == 0 { &[] } else { &previous };
        previous = hmac_sha256(prk, &[start, info, &counter]);
        chunk.copy_from_slice(&previous[..chunk.len()]);
    }
}

/// Whether `a` and `b` are equal, in a time that depends on their lengths only.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// =============================================================================================
// AES-128, constant time: the sixteen bytes of the state in the lanes of a u128
// =============================================================================================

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
pub(crate) fn sub_bytes(x: u128) -> u128 {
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
pub(crate) fn shift_rows(x: u128) -> u128 {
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
pub(crate) fn mix_columns(x: u128) -> u128 {
    let r1 = rotr_columns(x, 8);
    let r2 = rotr_columns(x, 16);
    let r3 = rotr_columns(x, 24);
    xtime(x ^ r1) ^ r1 ^ r2 ^ r3
}

/// AES-128 with its expanded round keys.
#[derive(Clone)]
pub struct Aes128 {
    round_keys: [u128; 11],
}

impl Aes128 {
    pub fn new(key: &[u8; 16]) -> Self {
        let mut w = [0u32; 44];
        for (i, word) in w.iter_mut().take(4).enumerate() {
            *word = u32::from_le_bytes([key[4 * i], key[4 * i + 1], key[4 * i + 2], key[4 * i + 3]]);
        }
        let mut rcon = 1u8;
        for i in 4..44 {
            let mut t = w[i - 1];
            if i % 4 == 0 {
                // RotWord, then SubWord on four lanes, then the round constant.
                t = (sub_bytes(u128::from(t.rotate_right(8))) as u32) ^ u32::from(rcon);
                rcon = (rcon << 1) ^ if rcon & 0x80 != 0 { 0x1b } else { 0 };
            }
            w[i] = w[i - 4] ^ t;
        }
        let mut round_keys = [0u128; 11];
        for (r, key) in round_keys.iter_mut().enumerate() {
            *key = (0..4).fold(0u128, |acc, c| acc | u128::from(w[r * 4 + c]) << (32 * c));
        }
        Self { round_keys }
    }

    /// One block under the expanded AES-128 key, falling back if the host declines.
    pub fn encrypt_block_with(&self, block: &[u8; 16], ecb: Aes128Ecb) -> [u8; 16] {
        let mut out = *block;
        if ecb(&self.round_keys, &mut out) { out } else { self.encrypt_block(block) }
    }

    pub fn encrypt_block(&self, block: &[u8; 16]) -> [u8; 16] {
        let mut s = u128::from_le_bytes(*block) ^ self.round_keys[0];
        for round in 1..10 {
            s = mix_columns(shift_rows(sub_bytes(s))) ^ self.round_keys[round];
        }
        s = shift_rows(sub_bytes(s)) ^ self.round_keys[10];
        s.to_le_bytes()
    }

    pub fn decrypt_block(&self, block: &[u8; 16]) -> [u8; 16] {
        fn inv_affine(x: u128) -> u128 {
            rotl_lanes(x, 1) ^ rotl_lanes(x, 3) ^ rotl_lanes(x, 6) ^ lanes(0x05)
        }
        let mut s = u128::from_le_bytes(*block) ^ self.round_keys[10];
        for round in (0..10).rev() {
            let bytes = s.to_le_bytes();
            s = u128::from_le_bytes(core::array::from_fn(|i| {
                let row = i % 4;
                bytes[4 * ((i / 4 + 4 - row) % 4) + row]
            }));
            // Undo the affine map on either side of the forward S-box to get InvSubBytes.
            s = inv_affine(sub_bytes(inv_affine(s))) ^ self.round_keys[round];
            if round != 0 {
                s = mix_columns(s ^ xtime(xtime(s ^ rotr_columns(s, 16))));
            }
        }
        s.to_le_bytes()
    }
}

// =============================================================================================
// AES-128-GCM
// =============================================================================================

/// Shoup's four-bit GHASH window. The high bit represents x^0 (SP 800-38D).
#[derive(Clone)]
pub(crate) struct Ghash([u128; 16]);

impl Ghash {
    pub(crate) fn new(h: u128) -> Self {
        let mut table = [0; 16];
        let mut power = h;
        for bit in [8, 4, 2, 1] {
            for i in (0..16).step_by(bit * 2) {
                table[i + bit] = table[i] ^ power;
            }
            power = (power >> 1) ^ ((0xe1 << 120) & 0u128.wrapping_sub(power & 1));
        }
        Self(table)
    }

    fn mul(&self, mut x: u128) -> u128 {
        let mut z = 0u128;
        for _ in 0..32 {
            // Reduce the four outgoing coefficients together. No second table
            // indexed by the secret accumulator, even for the reduction.
            let r = z & 15;
            z = (z >> 4) ^ ((r ^ (r << 5) ^ (r << 6) ^ (r << 7)) << 117);
            let digit = x as u32 & 15;
            x >>= 4;
            // Each cache line is read in the same order for every digit.
            for (i, &v) in self.0.iter().enumerate() {
                let equal = ((digit ^ i as u32).wrapping_sub(1) >> 31) as u128;
                z ^= v & 0u128.wrapping_sub(equal);
            }
        }
        z
    }

    /// GHASH of the padded AAD, the padded ciphertext and their bit lengths.
    pub(crate) fn digest(&self, aad: &[u8], ciphertext: &[u8]) -> u128 {
        let mut hash = 0u128;
        for input in [aad, ciphertext] {
            for chunk in input.chunks(16) {
                let mut block = [0u8; 16];
                block[..chunk.len()].copy_from_slice(chunk);
                hash = self.mul(hash ^ u128::from_be_bytes(block));
            }
        }
        let lengths = (u128::from(aad.len() as u64 * 8) << 64) | u128::from(ciphertext.len() as u64 * 8);
        self.mul(hash ^ lengths)
    }
}

/// Single-block backend for QUIC header protection.
pub type Aes128Ecb = fn(&[u128; 11], &mut [u8; 16]) -> bool;

/// Trusted AES-128-GCM counter backend. Round keys are in little-endian byte order.
/// XOR the payload starting at counter 2, or return false with the payload unchanged.
pub type Aes128Ctr = fn(&[u128; 11], &[u8; 12], &mut [u8]) -> bool;

/// Trusted whole-record backend. On seal, fill the tag. On open, authenticate
/// before decrypting. A declined operation leaves both buffers untouched.
#[derive(Clone, Copy)]
pub struct AesGcmBackend<const K: usize> {
    pub seal: fn(&[u128; K], &[u8; 12], &[u8], &mut [u8], &mut [u8; 16]) -> bool,
    /// None declines acceleration. Some(false) is a definitive authentication failure.
    pub open: fn(&[u128; K], &[u8; 12], &[u8], &mut [u8], &[u8; 16]) -> Option<bool>,
}

pub type Aes128GcmBackend = AesGcmBackend<11>;

/// AES-128-GCM with 96-bit nonces and 128-bit tags, keyed once.
#[derive(Clone)]
pub struct Aes128Gcm {
    aes: Aes128,
    hash: Ghash,
    pub(crate) backend: Option<Aes128GcmBackend>,
    pub(crate) ctr: Option<Aes128Ctr>,
}

impl Aes128Gcm {
    pub fn new(key: &[u8; 16]) -> Self {
        let aes = Aes128::new(key);
        let hash = Ghash::new(u128::from_be_bytes(aes.encrypt_block(&[0; 16])));
        Self { aes, hash, backend: None, ctr: None }
    }

    pub fn set_backend(&mut self, backend: Aes128GcmBackend) {
        self.backend = Some(backend);
    }

    fn counter(nonce: &[u8; 12], n: u32) -> [u8; 16] {
        let mut block = [0u8; 16];
        block[..12].copy_from_slice(nonce);
        block[12..].copy_from_slice(&n.to_be_bytes());
        block
    }

    fn ctr_xor(&self, nonce: &[u8; 12], data: &mut [u8]) {
        if self.ctr.is_some_and(|ctr| ctr(&self.aes.round_keys, nonce, data)) {
            return;
        }
        for (i, chunk) in data.chunks_mut(16).enumerate() {
            let pad = self.aes.encrypt_block(&Self::counter(nonce, 2 + i as u32));
            for (b, p) in chunk.iter_mut().zip(pad) {
                *b ^= p;
            }
        }
    }

    fn tag(&self, nonce: &[u8; 12], aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
        let hash = self.hash.digest(aad, ciphertext);
        let mask = self.aes.encrypt_block(&Self::counter(nonce, 1));
        (hash ^ u128::from_be_bytes(mask)).to_be_bytes()
    }

    pub(crate) fn seal_in_place(&self, nonce: &[u8; 12], aad: &[u8], data: &mut [u8]) -> [u8; 16] {
        let mut tag = [0; 16];
        if let Some(backend) = self.backend {
            if (backend.seal)(&self.aes.round_keys, nonce, aad, data, &mut tag) {
                return tag;
            }
        }
        self.ctr_xor(nonce, data);
        self.tag(nonce, aad, data)
    }

    /// Appends the ciphertext of `plain` and its tag to `out`. A nonce is used once per key.
    pub fn seal(&self, nonce: &[u8; 12], aad: &[u8], plain: &[u8], out: &mut Vec<u8>) {
        let start = out.len();
        out.reserve(plain.len() + 16);
        out.extend_from_slice(plain);
        let tag = self.seal_in_place(nonce, aad, &mut out[start..]);
        out.extend_from_slice(&tag);
    }

    /// Checks the tag, then appends the plaintext to `out`. False (and nothing appended) for a
    /// forgery or a damaged record.
    pub fn open(&self, nonce: &[u8; 12], aad: &[u8], sealed: &[u8], out: &mut Vec<u8>) -> bool {
        let Some((ciphertext, tag)) = sealed.split_last_chunk::<16>() else { return false };
        let start = out.len();
        if let Some(backend) = self.backend {
            out.extend_from_slice(ciphertext);
            if let Some(valid) = (backend.open)(&self.aes.round_keys, nonce, aad, &mut out[start..], tag) {
                if !valid {
                    out.truncate(start);
                }
                return valid;
            }
            out.truncate(start);
        }
        if !constant_time_eq(&self.tag(nonce, aad, ciphertext), tag) {
            return false;
        }
        out.extend_from_slice(ciphertext);
        self.ctr_xor(nonce, &mut out[start..]);
        true
    }
}

pub fn aes128_gcm_seal(key: &[u8; 16], nonce: &[u8; 12], aad: &[u8], plain: &[u8], out: &mut Vec<u8>) {
    Aes128Gcm::new(key).seal(nonce, aad, plain, out)
}

pub fn aes128_gcm_open(key: &[u8; 16], nonce: &[u8; 12], aad: &[u8], ct_and_tag: &[u8], out: &mut Vec<u8>) -> bool {
    Aes128Gcm::new(key).open(nonce, aad, ct_and_tag, out)
}

// =============================================================================================
// X25519 (RFC 7748)
// =============================================================================================

/// An element of GF(2^255 - 19): five 51-bit limbs, little-endian.
#[derive(Clone, Copy)]
struct Fe([u64; 5]);

const MASK51: u64 = (1 << 51) - 1;

impl Fe {
    const ZERO: Fe = Fe([0; 5]);
    const ONE: Fe = Fe([1, 0, 0, 0, 0]);

    fn from_bytes(b: &[u8; 32]) -> Fe {
        let word = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        Fe([word(0) & MASK51, (word(6) >> 3) & MASK51, (word(12) >> 6) & MASK51, (word(19) >> 1) & MASK51, (word(24) >> 12) & MASK51])
    }

    fn carry(mut self) -> Fe {
        for i in 0..4 {
            self.0[i + 1] += self.0[i] >> 51;
            self.0[i] &= MASK51;
        }
        self.0[0] += 19 * (self.0[4] >> 51);
        self.0[4] &= MASK51;
        self.0[1] += self.0[0] >> 51;
        self.0[0] &= MASK51;
        self
    }

    fn add(self, o: Fe) -> Fe {
        Fe(core::array::from_fn(|i| self.0[i] + o.0[i])).carry()
    }

    /// `self - o`, with 2p added so that no limb goes below zero (limbs of both below 2^52).
    fn sub(self, o: Fe) -> Fe {
        const TWO_P: [u64; 5] = [0xF_FFFF_FFFF_FFDA, 0xF_FFFF_FFFF_FFFE, 0xF_FFFF_FFFF_FFFE, 0xF_FFFF_FFFF_FFFE, 0xF_FFFF_FFFF_FFFE];
        Fe(core::array::from_fn(|i| self.0[i] + TWO_P[i] - o.0[i])).carry()
    }

    fn mul(self, o: Fe) -> Fe {
        let a = self.0.map(u128::from);
        let b = o.0.map(u128::from);
        let b19 = [0, b[1] * 19, b[2] * 19, b[3] * 19, b[4] * 19];
        let r = [
            a[0] * b[0] + a[1] * b19[4] + a[2] * b19[3] + a[3] * b19[2] + a[4] * b19[1],
            a[0] * b[1] + a[1] * b[0] + a[2] * b19[4] + a[3] * b19[3] + a[4] * b19[2],
            a[0] * b[2] + a[1] * b[1] + a[2] * b[0] + a[3] * b19[4] + a[4] * b19[3],
            a[0] * b[3] + a[1] * b[2] + a[2] * b[1] + a[3] * b[0] + a[4] * b19[4],
            a[0] * b[4] + a[1] * b[3] + a[2] * b[2] + a[3] * b[1] + a[4] * b[0],
        ];
        let mut out = [0u64; 5];
        let mut carry = 0u128;
        for i in 0..5 {
            let v = r[i] + carry;
            out[i] = (v as u64) & MASK51;
            carry = v >> 51;
        }
        out[0] += (carry * 19) as u64;
        Fe(out).carry()
    }

    fn square(self) -> Fe {
        self.mul(self)
    }

    fn mul_small(self, k: u64) -> Fe {
        let mut out = [0u64; 5];
        let mut carry = 0u128;
        for i in 0..5 {
            let v = u128::from(self.0[i]) * u128::from(k) + carry;
            out[i] = (v as u64) & MASK51;
            carry = v >> 51;
        }
        out[0] += (carry * 19) as u64;
        Fe(out).carry()
    }

    /// self^(p - 2): the inverse (0 for 0). The exponent is public: a fixed sequence.
    fn invert(self) -> Fe {
        // p - 2 = 2^255 - 21: bits 254..5 set, then 0b01011.
        let mut result = Fe::ONE;
        for bit in (0..255).rev() {
            result = result.square();
            let set = bit >= 5 || (0b01011 >> bit) & 1 == 1;
            if set {
                result = result.mul(self);
            }
        }
        result
    }

    fn to_bytes(self) -> [u8; 32] {
        let mut t = self.carry().carry().0;
        // t < 2^255 + small: subtract p once if t >= p.
        let mut q = (t[0] + 19) >> 51;
        for limb in &t[1..] {
            q = (limb + q) >> 51;
        }
        t[0] += 19 * q;
        for i in 0..4 {
            t[i + 1] += t[i] >> 51;
            t[i] &= MASK51;
        }
        t[4] &= MASK51;
        let mut out = [0u8; 32];
        let mut acc = 0u128;
        let mut bits = 0;
        let mut at = 0;
        for limb in t {
            acc |= u128::from(limb) << bits;
            bits += 51;
            while bits >= 8 && at < 32 {
                out[at] = acc as u8;
                acc >>= 8;
                bits -= 8;
                at += 1;
            }
        }
        if at < 32 {
            out[at] = acc as u8;
        }
        out
    }

    /// Swaps `a` and `b` when `swap` is 1, without a branch.
    fn cswap(swap: u64, a: &mut Fe, b: &mut Fe) {
        let mask = 0u64.wrapping_sub(swap);
        for i in 0..5 {
            let t = mask & (a.0[i] ^ b.0[i]);
            a.0[i] ^= t;
            b.0[i] ^= t;
        }
    }
}

/// X25519(scalar, u) (RFC 7748 section 5).
pub fn x25519(scalar: &[u8; 32], u: &[u8; 32]) -> [u8; 32] {
    let mut k = *scalar;
    k[0] &= 248;
    k[31] &= 127;
    k[31] |= 64;
    let x1 = Fe::from_bytes(u);
    let (mut x2, mut z2, mut x3, mut z3) = (Fe::ONE, Fe::ZERO, x1, Fe::ONE);
    let mut swap = 0u64;
    for t in (0..255).rev() {
        let bit = u64::from((k[t / 8] >> (t % 8)) & 1);
        swap ^= bit;
        Fe::cswap(swap, &mut x2, &mut x3);
        Fe::cswap(swap, &mut z2, &mut z3);
        swap = bit;
        let a = x2.add(z2);
        let aa = a.square();
        let b = x2.sub(z2);
        let bb = b.square();
        let e = aa.sub(bb);
        let c = x3.add(z3);
        let d = x3.sub(z3);
        let da = d.mul(a);
        let cb = c.mul(b);
        x3 = da.add(cb).square();
        z3 = x1.mul(da.sub(cb).square());
        x2 = aa.mul(bb);
        z2 = e.mul(aa.add(e.mul_small(121665)));
    }
    Fe::cswap(swap, &mut x2, &mut x3);
    Fe::cswap(swap, &mut z2, &mut z3);
    x2.mul(z2.invert()).to_bytes()
}

/// The public key of an X25519 secret: X25519(secret, 9).
pub fn x25519_public(secret: &[u8; 32]) -> [u8; 32] {
    let mut nine = [0u8; 32];
    nine[0] = 9;
    x25519(secret, &nine)
}

// =============================================================================================
// P-256
// =============================================================================================

/// Little-endian 64-bit limbs.
type Uint = [u64; 4];
const ONE: Uint = [1, 0, 0, 0];

struct Modulus {
    m: Uint,
    /// R^2 mod m (R = 2^256).
    rr: Uint,
    /// -1/m[0] mod 2^64.
    factor: u64,
}

const P: Modulus = Modulus { m: [0xffffffffffffffff, 0x00000000ffffffff, 0, 0xffffffff00000001], rr: [3, 0xfffffffbffffffff, 0xfffffffffffffffe, 0x00000004fffffffd], factor: 1 };
const N: Modulus = Modulus {
    m: [0xf3b9cac2fc632551, 0xbce6faada7179e84, 0xffffffffffffffff, 0xffffffff00000000],
    rr: [0x83244c95be79eea2, 0x4699799c49bd6fa6, 0x2845b2392b6bec59, 0x66e12d94f3d95620],
    factor: 0xccd1c8aaee00bc4f,
};
const B: Uint = [0x3bce3c3e27d2604b, 0x651d06b0cc53b0f6, 0xb3ebbd55769886bc, 0x5ac635d8aa3a93e7];
const GX: Uint = [0xf4a13945d898c296, 0x77037d812deb33a0, 0xf8bce6e563a440f2, 0x6b17d1f2e12c4247];
const GY: Uint = [0xcbb6406837bf51f5, 0x2bce33576b315ece, 0x8ee7eb4a7c0f9e16, 0x4fe342e2fe1a7f9b];

fn uint(bytes: &[u8; 32]) -> Uint {
    core::array::from_fn(|i| u64::from_be_bytes(bytes[(3 - i) * 8..(4 - i) * 8].try_into().unwrap()))
}

fn uint_bytes(v: &Uint) -> [u8; 32] {
    let mut out = [0u8; 32];
    for i in 0..4 {
        out[(3 - i) * 8..(4 - i) * 8].copy_from_slice(&v[i].to_be_bytes());
    }
    out
}

fn subtract(a: Uint, b: Uint) -> (Uint, u64) {
    let mut borrow = 0u64;
    let diff = core::array::from_fn(|i| {
        let (d, b1) = a[i].overflowing_sub(b[i]);
        let (d, b2) = d.overflowing_sub(borrow);
        borrow = u64::from(b1 | b2);
        d
    });
    (diff, borrow)
}

fn add(a: Uint, b: Uint) -> (Uint, u64) {
    let mut carry = 0u128;
    let sum = core::array::from_fn(|i| {
        let w = u128::from(a[i]) + u128::from(b[i]) + carry;
        carry = w >> 64;
        w as u64
    });
    (sum, carry as u64)
}

/// `a` where `mask` is all ones, `b` where it is 0.
fn select(mask: u64, a: Uint, b: Uint) -> Uint {
    core::array::from_fn(|i| (a[i] & mask) | (b[i] & !mask))
}

fn is_zero(v: &Uint) -> bool {
    v.iter().fold(0, |acc, w| acc | w) == 0
}

/// Whether `v` < `m`.
fn below(v: Uint, m: Uint) -> bool {
    subtract(v, m).1 == 1
}

impl Modulus {
    /// (carry * 2^256 + value) below 2m, reduced below m without a branch.
    fn reduce(&self, value: Uint, carry: u64) -> Uint {
        let (diff, borrow) = subtract(value, self.m);
        let take_diff = carry | (borrow ^ 1);
        select(0u64.wrapping_sub(take_diff), diff, value)
    }

    fn add(&self, a: Uint, b: Uint) -> Uint {
        let (sum, carry) = add(a, b);
        self.reduce(sum, carry)
    }

    fn sub(&self, a: Uint, b: Uint) -> Uint {
        let (diff, borrow) = subtract(a, b);
        let m = self.m.map(|w| w & 0u64.wrapping_sub(borrow));
        add(diff, m).0
    }

    /// Montgomery multiplication: a * b / R mod m.
    fn mul(&self, a: Uint, b: Uint) -> Uint {
        let mut t = [0u64; 9];
        for (i, ai) in a.into_iter().enumerate() {
            let mut carry = 0u128;
            for (j, bj) in b.into_iter().enumerate() {
                let v = u128::from(ai) * u128::from(bj) + u128::from(t[i + j]) + carry;
                t[i + j] = v as u64;
                carry = v >> 64;
            }
            t[i + 4] = carry as u64;
        }
        for i in 0..4 {
            let q = t[i].wrapping_mul(self.factor);
            let mut carry = 0u128;
            for (j, mj) in self.m.into_iter().enumerate() {
                let v = u128::from(q) * u128::from(mj) + u128::from(t[i + j]) + carry;
                t[i + j] = v as u64;
                carry = v >> 64;
            }
            for limb in &mut t[i + 4..] {
                let v = u128::from(*limb) + carry;
                *limb = v as u64;
                carry = v >> 64;
            }
        }
        self.reduce(t[4..8].try_into().unwrap(), t[8])
    }

    fn mont(&self, a: Uint) -> Uint {
        self.mul(a, self.rr)
    }

    fn square(&self, a: Uint) -> Uint {
        self.mul(a, a)
    }

    /// Fermat inversion of a Montgomery residue (0 for 0). The exponent is public.
    fn inverse(&self, a: Uint) -> Uint {
        let exponent = subtract(self.m, [2, 0, 0, 0]).0;
        let mut result = self.mont(ONE);
        for i in (0..256).rev() {
            result = self.square(result);
            if (exponent[i / 64] >> (i % 64)) & 1 == 1 {
                result = self.mul(result, a);
            }
        }
        result
    }
}

/// A point in projective coordinates (X : Y : Z), each in Montgomery form; Z = 0 is the
/// point at infinity.
#[derive(Clone, Copy)]
struct Point {
    x: Uint,
    y: Uint,
    z: Uint,
}

impl Point {
    fn identity() -> Point {
        Point { x: [0; 4], y: P.mont(ONE), z: [0; 4] }
    }

    fn from_affine(x: Uint, y: Uint) -> Point {
        Point { x: P.mont(x), y: P.mont(y), z: P.mont(ONE) }
    }

    fn generator() -> Point {
        Point::from_affine(GX, GY)
    }

    /// Complete addition for a = -3 (Renes, Costello, Batina 2015, Algorithm 4): the same
    /// sequence of field operations for every pair of inputs, the identity and P + P
    /// included.
    fn add(&self, o: &Point) -> Point {
        let b = P.mont(B);
        let (x1, y1, z1, x2, y2, z2) = (self.x, self.y, self.z, o.x, o.y, o.z);
        let mut t0 = P.mul(x1, x2);
        let mut t1 = P.mul(y1, y2);
        let mut t2 = P.mul(z1, z2);
        let mut t3 = P.add(x1, y1);
        let mut t4 = P.add(x2, y2);
        t3 = P.mul(t3, t4);
        t4 = P.add(t0, t1);
        t3 = P.sub(t3, t4);
        t4 = P.add(y1, z1);
        let mut x3 = P.add(y2, z2);
        t4 = P.mul(t4, x3);
        x3 = P.add(t1, t2);
        t4 = P.sub(t4, x3);
        x3 = P.add(x1, z1);
        let mut y3 = P.add(x2, z2);
        x3 = P.mul(x3, y3);
        y3 = P.add(t0, t2);
        y3 = P.sub(x3, y3);
        let mut z3 = P.mul(b, t2);
        x3 = P.sub(y3, z3);
        z3 = P.add(x3, x3);
        x3 = P.add(x3, z3);
        z3 = P.sub(t1, x3);
        x3 = P.add(t1, x3);
        y3 = P.mul(b, y3);
        t1 = P.add(t2, t2);
        t2 = P.add(t1, t2);
        y3 = P.sub(y3, t2);
        y3 = P.sub(y3, t0);
        t1 = P.add(y3, y3);
        y3 = P.add(t1, y3);
        t1 = P.add(t0, t0);
        t0 = P.add(t1, t0);
        t0 = P.sub(t0, t2);
        t1 = P.mul(t4, y3);
        t2 = P.mul(t0, y3);
        y3 = P.mul(x3, z3);
        y3 = P.add(y3, t2);
        x3 = P.mul(x3, t3);
        x3 = P.sub(x3, t1);
        z3 = P.mul(t4, z3);
        t1 = P.mul(t3, t0);
        z3 = P.add(z3, t1);
        Point { x: x3, y: y3, z: z3 }
    }

    fn cswap(swap: u64, a: &mut Point, b: &mut Point) {
        let mask = 0u64.wrapping_sub(swap);
        let (na, nb) = (Point { x: select(mask, b.x, a.x), y: select(mask, b.y, a.y), z: select(mask, b.z, a.z) }, Point { x: select(mask, a.x, b.x), y: select(mask, a.y, b.y), z: select(mask, a.z, b.z) });
        *a = na;
        *b = nb;
    }

    /// `k` times the point: a ladder of 256 steps, each one addition and one doubling, with
    /// a constant-time swap; the same work for every scalar.
    fn mul(&self, k: &Uint) -> Point {
        let mut r0 = Point::identity();
        let mut r1 = *self;
        for i in (0..256).rev() {
            let bit = (k[i / 64] >> (i % 64)) & 1;
            Point::cswap(bit, &mut r0, &mut r1);
            r1 = r0.add(&r1);
            r0 = r0.add(&r0);
            Point::cswap(bit, &mut r0, &mut r1);
        }
        r0
    }

    /// The affine coordinates (plain integers), or `None` at infinity.
    fn to_affine(&self) -> Option<(Uint, Uint)> {
        if is_zero(&self.z) {
            return None;
        }
        let zi = P.inverse(self.z);
        Some((P.mul(P.mul(self.x, zi), ONE), P.mul(P.mul(self.y, zi), ONE)))
    }

    /// An uncompressed SEC1 point on the curve.
    fn decode(bytes: &[u8; 65]) -> Option<Point> {
        if bytes[0] != 4 {
            return None;
        }
        let x = uint(bytes[1..33].try_into().unwrap());
        let y = uint(bytes[33..].try_into().unwrap());
        if !below(x, P.m) || !below(y, P.m) {
            return None;
        }
        let p = Point::from_affine(x, y);
        let x3 = P.mul(P.square(p.x), p.x);
        let three_x = P.add(p.x, P.add(p.x, p.x));
        (P.square(p.y) == P.add(P.sub(x3, three_x), P.mont(B))).then_some(p)
    }

    fn encode(x: &Uint, y: &Uint) -> [u8; 65] {
        let mut out = [0u8; 65];
        out[0] = 4;
        out[1..33].copy_from_slice(&uint_bytes(x));
        out[33..].copy_from_slice(&uint_bytes(y));
        out
    }
}

/// A P-256 secret scalar in [1, n - 1].
fn scalar(d: &[u8; 32]) -> Option<Uint> {
    let d = uint(d);
    (!is_zero(&d) && below(d, N.m)).then_some(d)
}

/// Sum of two canonical SAE scalars modulo the group order.
pub(crate) fn p256_scalar_add_mod_n(a: &[u8; 32], b: &[u8; 32]) -> [u8; 32] {
    uint_bytes(&N.add(uint(a), uint(b)))
}

pub(crate) fn p256_sae_scalar_valid(d: &[u8; 32]) -> bool {
    let d = uint(d);
    below(ONE, d) & below(d, N.m)
}

pub(crate) fn p256_point_add(a: &[u8; 65], b: &[u8; 65]) -> Option<[u8; 65]> {
    let (x, y) = Point::decode(a)?.add(&Point::decode(b)?).to_affine()?;
    Some(Point::encode(&x, &y))
}

pub(crate) fn p256_point_neg(a: &[u8; 65]) -> Option<[u8; 65]> {
    Point::decode(a)?;
    let mut out = *a;
    let y = uint(a[33..].try_into().unwrap());
    out[33..].copy_from_slice(&uint_bytes(&P.sub([0; 4], y)));
    Some(out)
}

pub(crate) fn p256_point_mul(a: &[u8; 65], k: &[u8; 32]) -> Option<[u8; 65]> {
    let (x, y) = Point::decode(a)?.mul(&scalar(k)?).to_affine()?;
    Some(Point::encode(&x, &y))
}

/// Square root of a Montgomery residue, and a 0/1 validity bit. P = 3 mod 4.
pub(crate) fn p256_mod_p_sqrt(rhs: Uint) -> (Uint, u8) {
    // (P + 1) / 4, little-endian limbs.
    const EXP: Uint = [0, 0x40000000, 0x4000000000000000, 0x3fffffffc0000000];
    let mut y = P.mont(ONE);
    for bit in (0..254).rev() {
        y = P.square(y);
        if EXP[bit / 64] >> (bit % 64) & 1 != 0 {
            y = P.mul(y, rhs);
        }
    }
    (y, is_zero(&P.sub(P.square(y), rhs)) as u8)
}

/// Compute the full candidate even for a noncanonical x or a nonsquare RHS.
pub(crate) fn p256_from_x_and_parity(bytes: &[u8; 32], parity: u8) -> ([u8; 65], u8) {
    let x = uint(bytes);
    let xm = P.mont(P.reduce(x, 0));
    let rhs = P.add(P.sub(P.mul(P.square(xm), xm), P.add(xm, P.add(xm, xm))), P.mont(B));
    let (ym, valid) = p256_mod_p_sqrt(rhs);
    let y = P.mul(ym, ONE);
    let negate = 0u64.wrapping_sub((y[0] ^ u64::from(parity)) & 1);
    (Point::encode(&x, &select(negate, P.sub([0; 4], y), y)), valid & below(x, P.m) as u8)
}

/// The uncompressed public point of secret `d`.
pub fn p256_public_from_secret(d: &[u8; 32]) -> Option<[u8; 65]> {
    let (x, y) = Point::generator().mul(&scalar(d)?).to_affine()?;
    Some(Point::encode(&x, &y))
}

/// The X9.63 private key (`04 || X || Y || d`, 97 bytes) of secret `d`.
pub fn p256_key_from_secret(d: &[u8; 32]) -> Option<[u8; 97]> {
    let point = p256_public_from_secret(d)?;
    let mut key = [0u8; 97];
    key[..65].copy_from_slice(&point);
    key[65..].copy_from_slice(d);
    Some(key)
}

/// A P-256 secret from 32 random bytes (or more, when those fall outside [1, n - 1]: a
/// chance of about 2^-32). `random` fills its buffer.
pub fn p256_secret_from(mut random: impl FnMut(&mut [u8; 32])) -> [u8; 32] {
    loop {
        let mut d = [0u8; 32];
        random(&mut d);
        if scalar(&d).is_some() {
            return d;
        }
    }
}

/// ECDH: the X coordinate of `d` times the peer's point.
pub fn p256_ecdh(d: &[u8; 32], peer_point: &[u8; 65]) -> Option<[u8; 32]> {
    let (x, _) = Point::decode(peer_point)?.mul(&scalar(d)?).to_affine()?;
    Some(uint_bytes(&x))
}

/// The hash as an integer reduced mod n (RFC 6979 bits2int then mod q, qlen = hlen = 256).
fn hash_scalar(hash: &[u8; 32]) -> Uint {
    N.reduce(uint(hash), 0)
}

/// Deterministic ECDSA-P256-SHA256 (RFC 6979): `r || s`.
pub fn p256_sign_rfc6979(d: &[u8; 32], msg: &[u8]) -> Option<[u8; 64]> {
    let dk = scalar(d)?;
    let hash = sha256(msg);
    let e = hash_scalar(&hash);
    let h1 = uint_bytes(&e); // bits2octets
    let mut v = [1u8; 32];
    let mut k = [0u8; 32];
    k = hmac_sha256(&k, &[&v, &[0], d, &h1]);
    v = hmac_sha256(&k, &[&v]);
    k = hmac_sha256(&k, &[&v, &[1], d, &h1]);
    v = hmac_sha256(&k, &[&v]);
    loop {
        v = hmac_sha256(&k, &[&v]);
        if let Some(nonce) = scalar(&v) {
            if let Some((x, _)) = Point::generator().mul(&nonce).to_affine() {
                let r = N.reduce(x, 0);
                let k_inv = N.inverse(N.mont(nonce));
                let rd = N.mul(N.mont(r), dk);
                let s = N.mul(k_inv, N.add(e, rd));
                if !is_zero(&r) && !is_zero(&s) {
                    let mut sig = [0u8; 64];
                    sig[..32].copy_from_slice(&uint_bytes(&r));
                    sig[32..].copy_from_slice(&uint_bytes(&s));
                    return Some(sig);
                }
            }
        }
        k = hmac_sha256(&k, &[&v, &[0]]);
        v = hmac_sha256(&k, &[&v]);
    }
}

/// Verifies `r || s` over SHA-256(`msg`) with the uncompressed point.
pub fn p256_verify(point: &[u8; 65], msg: &[u8], sig_raw: &[u8; 64]) -> bool {
    let Some(q) = Point::decode(point) else { return false };
    let r = uint(sig_raw[..32].try_into().unwrap());
    let s = uint(sig_raw[32..].try_into().unwrap());
    if is_zero(&r) || is_zero(&s) || !below(r, N.m) || !below(s, N.m) {
        return false;
    }
    let e = hash_scalar(&sha256(msg));
    let w = N.inverse(N.mont(s));
    let u1 = N.mul(e, w);
    let u2 = N.mul(r, w);
    let sum = Point::generator().mul(&u1).add(&q.mul(&u2));
    match sum.to_affine() {
        Some((x, _)) => N.reduce(x, 0) == r,
        None => false,
    }
}

// =============================================================================================
// DER: ECDSA signatures, the X.509 TLS needs
// =============================================================================================

const OID_EC_PUBLIC_KEY: &[u8] = &[0x06, 0x07, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
const OID_PRIME256V1: &[u8] = &[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
const OID_ECDSA_SHA256: &[u8] = &[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02];
const OID_COMMON_NAME: &[u8] = &[0x06, 0x03, 0x55, 0x04, 0x03];
const OID_BASIC_CONSTRAINTS: &[u8] = &[0x06, 0x03, 0x55, 0x1D, 0x13];
const OID_KEY_USAGE: &[u8] = &[0x06, 0x03, 0x55, 0x1D, 0x0F];
const OID_EXT_KEY_USAGE: &[u8] = &[0x06, 0x03, 0x55, 0x1D, 0x25];
const OID_SERVER_AUTH: &[u8] = &[0x06, 0x08, 0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];
const OID_SUBJECT_ALT_NAME: &[u8] = &[0x06, 0x03, 0x55, 0x1D, 0x11];
/// The fleet identity extension (non-critical, private OID 2.25.<uuid>): an OCTET STRING with
/// the machine's fleet credential. The same OID as `platform/network/src/tls.rs`.
pub const OID_FLEET_IDENTITY: &[u8] = &[0x06, 0x14, 0x69, 0x81, 0xDA, 0xEB, 0xB4, 0xD9, 0x85, 0xD6, 0xB3, 0xB1, 0xCA, 0xE5, 0xBA, 0x8B, 0xAD, 0x96, 0xA3, 0x95, 0xDC, 0x74];

pub fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + 6);
    out.push(tag);
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let bytes = (len as u32).to_be_bytes();
        let skip = bytes.iter().take_while(|b| **b == 0).count();
        out.push(0x80 | (4 - skip) as u8);
        out.extend_from_slice(&bytes[skip..]);
    }
    out.extend_from_slice(content);
    out
}

fn der_seq(parts: &[&[u8]]) -> Vec<u8> {
    der_tlv(0x30, &parts.concat())
}

/// A non-negative INTEGER from big-endian magnitude bytes.
fn der_uint(bytes: &[u8]) -> Vec<u8> {
    let skip = bytes.iter().take_while(|b| **b == 0).count().min(bytes.len().saturating_sub(1));
    let trimmed = if bytes.is_empty() { &[0u8][..] } else { &bytes[skip..] };
    let mut content = Vec::with_capacity(trimmed.len() + 1);
    if trimmed[0] & 0x80 != 0 {
        content.push(0);
    }
    content.extend_from_slice(trimmed);
    der_tlv(0x02, &content)
}

fn der_bit_string(bytes: &[u8]) -> Vec<u8> {
    let mut content = Vec::with_capacity(bytes.len() + 1);
    content.push(0);
    content.extend_from_slice(bytes);
    der_tlv(0x03, &content)
}

/// One DER TLV: (tag, content, rest). Definite lengths of up to 4 bytes.
pub fn der_read(buf: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = buf.split_first()?;
    let (&first, mut rest) = rest.split_first()?;
    let len = if first < 0x80 {
        first as usize
    } else {
        let n = (first & 0x7F) as usize;
        if n == 0 || n > 4 || rest.len() < n {
            return None;
        }
        let len = rest[..n].iter().fold(0usize, |acc, b| (acc << 8) | *b as usize);
        rest = &rest[n..];
        len
    };
    if rest.len() < len {
        return None;
    }
    Some((tag, &rest[..len], &rest[len..]))
}

/// ECDSA-Sig-Value (DER) from `r || s`.
pub fn ecdsa_der_from_raw(raw: &[u8; 64]) -> Vec<u8> {
    der_seq(&[&der_uint(&raw[..32]), &der_uint(&raw[32..])])
}

/// `r || s` from an ECDSA-Sig-Value (DER) of P-256.
pub fn ecdsa_raw_from_der(der: &[u8]) -> Option<[u8; 64]> {
    let (0x30, body, rest) = der_read(der)? else { return None };
    if !rest.is_empty() {
        return None;
    }
    let (0x02, r, body) = der_read(body)? else { return None };
    let (0x02, s, body) = der_read(body)? else { return None };
    if !body.is_empty() {
        return None;
    }
    let mut raw = [0u8; 64];
    let (raw_r, raw_s) = raw.split_at_mut(32);
    for (value, out) in [(r, raw_r), (s, raw_s)] {
        let value = match value {
            [0, rest @ ..] if !rest.is_empty() => rest,
            _ => value,
        };
        if value.is_empty() || value.len() > 32 {
            return None;
        }
        out[32 - value.len()..].copy_from_slice(value);
    }
    Some(raw)
}

/// A self-signed X.509 v3 certificate for the P-256 key `key_x963` (`04 || X || Y || d`):
/// subject and issuer `CN=cn`, valid 2025 to 2099, an end-entity TLS server key, with the
/// fleet identity extension when `fleet_cred` is given; ECDSA-SHA256, RFC 6979 nonce.
pub fn build_p256_x509_cert(key_x963: &[u8; 97], cn: &str, fleet_cred: Option<&[u8]>) -> Vec<u8> {
    let validity = der_seq(&[&der_tlv(0x17, b"250101000000Z"), &der_tlv(0x18, b"20991231235959Z")]);
    let fleet = fleet_cred.map(|cred| der_seq(&[OID_FLEET_IDENTITY, &der_tlv(0x04, cred)]));
    p256_server_cert(key_x963, cn, &sha256(&key_x963[..65]), &validity, fleet.as_deref())
}

/// A self-signed X.509 v3 certificate for the P-256 key `key_x963` that a browser takes for a
/// server reached by any of `dns_names` and `ips`, valid from `not_before` to `not_after` (Unix
/// seconds). Apple's clients refuse one valid for more than 398 days, or without the names.
pub fn build_p256_x509_cert_with_san(key_x963: &[u8; 97], cn: &str, dns_names: &[&str], ips: &[[u8; 4]], not_before: u64, not_after: u64) -> Vec<u8> {
    let mut names = Vec::new();
    for name in dns_names { names.extend(der_tlv(0x82, name.as_bytes())); }
    for ip in ips { names.extend(der_tlv(0x87, ip)); }
    let san = der_seq(&[OID_SUBJECT_ALT_NAME, &der_tlv(0x04, &der_tlv(0x30, &names))]);
    let validity = der_seq(&[&der_time(not_before), &der_time(not_after)]);
    // One issuer gives each certificate a serial number of its own (RFC 5280, 4.1.2.2): this
    // key's others have another validity or other names.
    let serial = sha256(&[&key_x963[..65], &validity, &san].concat());
    p256_server_cert(key_x963, cn, &serial, &validity, Some(&san))
}

/// An end-entity TLS server certificate, self-signed, with `extra` as its last extension.
fn p256_server_cert(key_x963: &[u8; 97], cn: &str, serial: &[u8; 32], validity: &[u8], extra: Option<&[u8]>) -> Vec<u8> {
    let point = &key_x963[..65];
    let d: &[u8; 32] = key_x963[65..].try_into().unwrap();
    let mut serial = *serial;
    serial[0] = (serial[0] & 0x7F) | 0x01; // positive, never zero-led
    let name = der_seq(&[&der_tlv(0x31, &der_seq(&[OID_COMMON_NAME, &der_tlv(0x0C, cn.as_bytes())]))]);
    let spki = der_seq(&[&der_seq(&[OID_EC_PUBLIC_KEY, OID_PRIME256V1]), &der_bit_string(point)]);
    let critical = [0x01, 0x01, 0xFF];
    let basic = der_seq(&[OID_BASIC_CONSTRAINTS, &critical, &der_tlv(0x04, &der_seq(&[]))]);
    let key_usage = der_seq(&[OID_KEY_USAGE, &critical, &der_tlv(0x04, &[0x03, 0x02, 0x07, 0x80])]);
    let eku = der_seq(&[OID_EXT_KEY_USAGE, &der_tlv(0x04, &der_seq(&[OID_SERVER_AUTH]))]);
    let exts = der_seq(&[&basic, &key_usage, &eku, extra.unwrap_or_default()]);
    let tbs = der_seq(&[&der_tlv(0xA0, &der_tlv(0x02, &[2])), &der_uint(&serial[..16]), &der_seq(&[OID_ECDSA_SHA256]), &name, validity, &name, &spki, &der_tlv(0xA3, &exts)]);
    let sig = p256_sign_rfc6979(d, &tbs).expect("the key's secret is a valid scalar");
    der_seq(&[&tbs, &der_seq(&[OID_ECDSA_SHA256]), &der_bit_string(&ecdsa_der_from_raw(&sig))])
}

/// A certificate's time (RFC 5280, 4.1.2.5): UTCTime through 2049, GeneralizedTime from 2050.
fn der_time(unix: u64) -> Vec<u8> {
    let (days, secs) = (unix / 86_400, unix % 86_400);
    // The civil date, in years that begin on 1 March of the 400-year era.
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    let rest = format!("{month:02}{day:02}{:02}{:02}{:02}Z", secs / 3600, secs / 60 % 60, secs % 60);
    if (1950..2050).contains(&year) { der_tlv(0x17, format!("{:02}{rest}", year % 100).as_bytes()) } else { der_tlv(0x18, format!("{year:04}{rest}").as_bytes()) }
}

/// What TLS takes from a leaf certificate.
#[cfg(feature = "std")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLeaf<'a> {
    /// The uncompressed P-256 public point of its SubjectPublicKeyInfo.
    pub point: [u8; 65],
    /// The fleet identity extension's content, when there is one.
    pub fleet_identity: Option<&'a [u8]>,
    /// The signed part, and the signature over it (`r || s`) when it is ECDSA.
    pub tbs: &'a [u8],
    pub signature_raw: Option<[u8; 64]>,
}

/// Parses a leaf certificate by position (never by search): its P-256 key, fleet identity and
/// signature. A key of another type is `TlsError::UnsupportedCertificate`.
#[cfg(feature = "std")]
pub fn parse_x509_leaf(der: &[u8]) -> Result<ParsedLeaf<'_>, TlsError> {
    let bad = TlsError::BadCertificate;
    let (0x30, cert, _) = der_read(der).ok_or(bad)? else { return Err(bad) };
    let (tag, tbs_body, after_tbs) = der_read(cert).ok_or(bad)?;
    if tag != 0x30 {
        return Err(bad);
    }
    let tbs = &cert[..cert.len() - after_tbs.len()];
    let mut fields = Vec::new();
    let mut rest = tbs_body;
    while !rest.is_empty() {
        let (tag, content, next) = der_read(rest).ok_or(bad)?;
        fields.push((tag, content));
        rest = next;
    }
    // version [0], serial, signature algorithm, issuer, validity, subject, spki, ...
    let skip = usize::from(fields.first().ok_or(bad)?.0 == 0xA0);
    let &(0x30, spki) = fields.get(skip + 5).ok_or(bad)? else { return Err(bad) };
    let (0x30, alg, after) = der_read(spki).ok_or(bad)? else { return Err(bad) };
    if !alg.starts_with(OID_EC_PUBLIC_KEY) || !alg[OID_EC_PUBLIC_KEY.len()..].starts_with(OID_PRIME256V1) {
        return Err(TlsError::UnsupportedCertificate);
    }
    let (0x03, bits, _) = der_read(after).ok_or(bad)? else { return Err(bad) };
    if bits.len() != 66 || bits[0] != 0 || bits[1] != 0x04 {
        return Err(TlsError::UnsupportedCertificate);
    }
    let point: [u8; 65] = bits[1..].try_into().unwrap();
    let mut fleet_identity = None;
    if let Some((_, exts)) = fields.iter().find(|(tag, _)| *tag == 0xA3) {
        let (0x30, mut list, _) = der_read(exts).ok_or(bad)? else { return Err(bad) };
        while !list.is_empty() {
            let (_, ext, next) = der_read(list).ok_or(bad)?;
            list = next;
            if let Some(value) = ext.strip_prefix(OID_FLEET_IDENTITY) {
                if let Some((0x04, text, _)) = der_read(value) {
                    fleet_identity = Some(text);
                }
            }
        }
    }
    let signature_raw = (|| {
        let (0x30, alg, after) = der_read(after_tbs)? else { return None };
        if alg != OID_ECDSA_SHA256 {
            return None;
        }
        let (0x03, bits, _) = der_read(after)? else { return None };
        ecdsa_raw_from_der(bits.strip_prefix(&[0])?)
    })();
    Ok(ParsedLeaf { point, fleet_identity, tbs, signature_raw })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ghash_windows_match_polynomial_multiplication() {
        let h = 0x66e94bd4ef8a2c3b884cfa59ca342b2e;
        let table = Ghash::new(h);
        for bit in 0..128 {
            let input = u128::MAX >> bit;
            let (mut v, mut expected) = (h, 0);
            for i in 0..128 {
                if input & (1 << (127 - i)) != 0 {
                    expected ^= v;
                }
                v = (v >> 1) ^ ((0xe1 << 120) & 0u128.wrapping_sub(v & 1));
            }
            assert_eq!(table.mul(input), expected);
        }
    }

    fn hex<const N: usize>(text: &str) -> [u8; N] {
        let text: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        assert_eq!(text.len(), N * 2, "a hex string of {N} bytes");
        core::array::from_fn(|i| u8::from_str_radix(core::str::from_utf8(&text[2 * i..2 * i + 2]).unwrap(), 16).unwrap())
    }

    #[test]
    fn rfc7748_x25519_rfc6979_p256_nist_aes128gcm_vectors() {
        // SHA-256 (FIPS 180-2 B.1), HMAC (RFC 4231 case 1), HKDF (RFC 5869 case 1).
        assert_eq!(sha256(b"abc"), hex::<32>("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"), "SHA-256 of abc");
        let long: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        let mut split = Sha256::new();
        split.update(&long[..13]);
        split.update(&long[13..700]);
        split.update(&long[700..]);
        assert_eq!(split.finish(), sha256(&long), "SHA-256 fed in pieces");
        assert_eq!(hmac_sha256(&[0x0b; 20], &[b"Hi There"]), hex::<32>("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"), "HMAC-SHA256");
        let prk = hkdf_extract(&hex::<13>("000102030405060708090a0b0c"), &[0x0b; 22]);
        assert_eq!(prk, hex::<32>("077709362c2e32df0ddc3f0dc47bba6390b6c73bb50f9c3122ec844ad7c2b3e5"), "HKDF-Extract");
        let mut okm = [0u8; 42];
        hkdf_expand(&prk, &hex::<10>("f0f1f2f3f4f5f6f7f8f9"), &mut okm);
        assert_eq!(okm, hex::<42>("3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"), "HKDF-Expand");

        // AES-128 (FIPS 197 C.1) and AES-128-GCM (SP 800-38D test cases 1 to 4).
        let aes = Aes128::new(&hex::<16>("000102030405060708090a0b0c0d0e0f"));
        assert_eq!(aes.encrypt_block(&hex::<16>("00112233445566778899aabbccddeeff")), hex::<16>("69c4e0d86a7b0430d8cdb78070b4c55a"), "AES-128 block");
        let gcm_case = |case: u8, key: [u8; 16], nonce: [u8; 12], aad: &[u8], plain: &[u8], expected: &[u8]| {
            let mut sealed = Vec::new();
            aes128_gcm_seal(&key, &nonce, aad, plain, &mut sealed);
            assert_eq!(sealed, expected, "GCM case {case}: ciphertext and tag");
            let mut opened = Vec::new();
            assert!(aes128_gcm_open(&key, &nonce, aad, &sealed, &mut opened) && opened == plain, "GCM case {case}: opens");
            let mut bad = sealed.clone();
            *bad.last_mut().unwrap() ^= 1;
            assert!(!aes128_gcm_open(&key, &nonce, aad, &bad, &mut Vec::new()), "GCM case {case}: a flipped tag bit is refused");
        };
        gcm_case(1, [0; 16], [0; 12], &[], &[], &hex::<16>("58e2fccefa7e3061367f1d57a4e7455a"));
        gcm_case(2, [0; 16], [0; 12], &[], &[0; 16], &hex::<32>("0388dace60b6a392f328c2b971b2fe78ab6e47d42cec13bdf53a67b21257bddf"));
        let key = hex::<16>("feffe9928665731c6d6a8f9467308308");
        let nonce = hex::<12>("cafebabefacedbaddecaf888");
        let plain = hex::<64>("d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b391aafd255");
        let ct = hex::<64>("42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e091473f5985");
        gcm_case(3, key, nonce, &[], &plain, &[&ct[..], &hex::<16>("4d5c2af327cd64a62cf35abd2ba6fab4")].concat());
        let aad = hex::<20>("feedfacedeadbeeffeedfacedeadbeefabaddad2");
        gcm_case(4, key, nonce, &aad, &plain[..60], &[&ct[..60], &hex::<16>("5bc94fbc3221a5db94fae95ae7121a47")].concat());

        // X25519 (RFC 7748 5.2 and 6.1).
        assert_eq!(
            x25519(&hex("a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4"), &hex("e6db6867583030db3594c1a424b15f7c726624ec26b3353b10a903a6d0ab1c4c")),
            hex::<32>("c3da55379de9c6908e94ea4df28d084f32eccf03491c71f754b4075577a28552"),
            "X25519 vector 1"
        );
        assert_eq!(
            x25519(&hex("4b66e9d4d1b4673c5ad22691957d6af5c11b6421e0ea01d42ca4169e7918ba0d"), &hex("e5210f12786811d3f4b7959d0538ae2c31dbe7106fc03c3efc4cd549c715a493")),
            hex::<32>("95cbde9476e8907d7aade45cb4b873f88b595a68799fa152e6f8f7647aac7957"),
            "X25519 vector 2"
        );
        let alice = hex::<32>("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
        let bob = hex::<32>("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb");
        assert_eq!(x25519_public(&alice), hex::<32>("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"), "X25519 Alice's public key");
        assert_eq!(x25519_public(&bob), hex::<32>("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f"), "X25519 Bob's public key");
        let shared = hex::<32>("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");
        assert_eq!(x25519(&alice, &x25519_public(&bob)), shared, "X25519 shared secret, Alice's side");
        assert_eq!(x25519(&bob, &x25519_public(&alice)), shared, "X25519 shared secret, Bob's side");

        // P-256 (RFC 6979 A.2.5, SHA-256, "sample"): the public key, the deterministic
        // signature, verification and its refusals, ECDH symmetry.
        let d = hex::<32>("C9AFA9D845BA75166B5C215767B1D6934E50C3DB36E89B127B8A622B120F6721");
        let public = p256_public_from_secret(&d).unwrap();
        assert_eq!(public, hex::<65>("0460FED4BA255A9D31C961EB74C6356D68C049B8923B61FA6CE669622E60F29FB67903FE1008B8BC99A41AE9E95628BC64F2F1B20C2D7E9F5177A3C294D4462299"), "P-256 public key");
        let sig = p256_sign_rfc6979(&d, b"sample").unwrap();
        assert_eq!(sig, hex::<64>("EFD48B2AACB6A8FD1140DD9CD45E81D69D2C877B56AAF991C34D0EA84EAF3716F7CB1C942D657C41D436C7A1B6E29F65F3E900DBB9AFF4064DC4AB2F843ACDA8"), "RFC 6979 signature");
        assert!(p256_verify(&public, b"sample", &sig), "P-256 verifies its own signature");
        assert!(!p256_verify(&public, b"Sample", &sig), "P-256 refuses another message");
        let mut flipped = sig;
        flipped[40] ^= 1;
        assert!(!p256_verify(&public, b"sample", &flipped), "P-256 refuses a changed s");
        let mut off_curve = public;
        off_curve[64] ^= 1;
        assert!(!p256_verify(&off_curve, b"sample", &sig) && p256_ecdh(&d, &off_curve).is_none(), "P-256 refuses a point off the curve");
        assert_eq!(ecdsa_raw_from_der(&ecdsa_der_from_raw(&sig)), Some(sig), "DER signature round trip");
        let other = p256_secret_from(|buf| *buf = sha256(b"the other side"));
        let other_public = p256_public_from_secret(&other).unwrap();
        assert_eq!(p256_ecdh(&d, &other_public), p256_ecdh(&other, &public), "P-256 ECDH is symmetric");
        assert!(p256_public_from_secret(&[0; 32]).is_none(), "0 is no secret");
    }

    #[cfg(feature = "std")]
    #[test]
    fn a_certificate_with_the_fleet_identity_parses_back() {
        let d = hex::<32>("C9AFA9D845BA75166B5C215767B1D6934E50C3DB36E89B127B8A622B120F6721");
        let public = p256_public_from_secret(&d).unwrap();
        let key = p256_key_from_secret(&d).unwrap();
        let cert = build_p256_x509_cert(&key, "makepados", Some(b"fleet-cred-test"));
        let leaf = parse_x509_leaf(&cert).unwrap();
        assert_eq!(leaf.point, public, "the certificate's key");
        assert_eq!(leaf.fleet_identity, Some(&b"fleet-cred-test"[..]), "the fleet identity extension round trip");
        assert!(p256_verify(&public, leaf.tbs, &leaf.signature_raw.unwrap()), "the self-signature verifies");
        assert_eq!(parse_x509_leaf(&build_p256_x509_cert(&key, "plain", None)).unwrap().fleet_identity, None, "no fleet identity when none is given");
        assert!(parse_x509_leaf(&cert[..cert.len() - 10]).is_err(), "a cut certificate is refused");
    }

    #[cfg(feature = "std")]
    #[test]
    fn a_certificate_with_names_is_taken_for_them_and_no_others() {
        use crate::x509::{parse_cert, verify_cert_signature, verify_hostname, X509Error, KEY_USAGE_DIGITAL_SIGNATURE};
        let key = p256_key_from_secret(&hex::<32>("C9AFA9D845BA75166B5C215767B1D6934E50C3DB36E89B127B8A622B120F6721")).unwrap();
        let build = |ips: &[[u8; 4]], from, to| build_p256_x509_cert_with_san(&key, "Scope", &["scope.local", "localhost"], ips, from, to);
        // 2026-12-26T09:30:15Z, and 391 days.
        let (from, to) = (1_798_277_415, 1_798_277_415 + 391 * 86_400);
        let der = build(&[[192, 0, 2, 7], [127, 0, 0, 1]], from, to);
        let cert = parse_cert(&der).unwrap();
        assert_eq!((cert.not_before, cert.not_after), (from, to));
        assert!(!cert.is_ca && cert.key_usage == KEY_USAGE_DIGITAL_SIGNATURE && cert.eku_server_auth == Some(true));
        assert!(cert.issuer_der == cert.subject_der && verify_cert_signature(&cert, &cert.pub_key));
        for name in ["scope.local", "SCOPE.local", "localhost", "192.0.2.7", "127.0.0.1"] { assert_eq!(verify_hostname(&cert, name), Ok(()), "{name}"); }
        for name in ["other.local", "a.scope.local", "192.0.2.8", "Scope", "::1"] { assert_eq!(verify_hostname(&cert, name), Err(X509Error::HostnameMismatch), "{name}"); }
        assert_eq!(&parse_x509_leaf(&der).unwrap().point[..], &key[..65]);

        // Leap days, the ends of years and centuries, and the switch of forms at 2050.
        for (unix, text) in [
            (0, &b"\x17\x0d700101000000Z"[..]), (1_709_164_800, b"\x17\x0d240229000000Z"), (1_767_225_599, b"\x17\x0d251231235959Z"),
            (2_524_607_999, b"\x17\x0d491231235959Z"), (2_524_608_000, b"\x18\x0f20500101000000Z"), (4_107_542_400, b"\x18\x0f21000301000000Z"),
        ] {
            assert_eq!(der_time(unix), text, "{unix}");
            let der = build(&[], unix, unix + 86_399);
            let cert = parse_cert(&der).unwrap();
            assert_eq!((cert.not_before, cert.not_after), (unix, unix + 86_399));
        }

        // Another certificate of the same key has another serial number.
        let serial = |der: &[u8]| { let (_, cert, _) = der_read(der).unwrap(); let (_, tbs, _) = der_read(cert).unwrap(); let (_, _, rest) = der_read(tbs).unwrap(); der_read(rest).unwrap().1.to_vec() };
        assert_ne!(serial(&der), serial(&build(&[[192, 0, 2, 7], [127, 0, 0, 1]], from + 1, to)));
        assert_ne!(serial(&der), serial(&build(&[[192, 0, 2, 8], [127, 0, 0, 1]], from, to)));
    }
}
