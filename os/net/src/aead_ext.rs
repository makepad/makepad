//! Extended AEAD ciphers in pure integer Rust (`#![forbid(unsafe_code)]`):
//! - AES-256 (FIPS 197, constant-time `u128` bitsliced S-box) & AES-256-GCM (SP 800-38D).
//! - ChaCha20-Poly1305 (RFC 8439), HChaCha20, and XChaCha20-Poly1305 (draft-irtf-cfrg-xchacha).

use crate::crypto::constant_time_eq;

// =============================================================================================
// AES-256 & AES-256-GCM (constant-time bitsliced u128 lanes)
// =============================================================================================

const fn lanes(byte: u8) -> u128 {
    byte as u128 * 0x0101_0101_0101_0101_0101_0101_0101_0101
}

const ONES: u128 = lanes(0x01);
const LOW7: u128 = lanes(0x7f);

#[inline]
fn lane_mask(x: u128) -> u128 {
    (x << 8).wrapping_sub(x)
}

#[inline]
fn xtime(a: u128) -> u128 {
    let hi = (a >> 7) & ONES;
    ((a & LOW7) << 1) ^ (hi << 4) ^ (hi << 3) ^ (hi << 1) ^ hi
}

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

#[inline]
fn rotl_lanes(x: u128, n: u32) -> u128 {
    ((x << n) & lanes(0xffu8 << n)) | ((x >> (8 - n)) & lanes(0xffu8 >> (8 - n)))
}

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

const fn lanes32(word: u32) -> u128 {
    word as u128 * 0x0000_0001_0000_0001_0000_0001_0000_0001
}

#[inline]
fn rotr_columns(v: u128, s: u32) -> u128 {
    ((v >> s) & lanes32(u32::MAX >> s)) | ((v << (32 - s)) & lanes32(u32::MAX << (32 - s)))
}

fn mix_columns(x: u128) -> u128 {
    let r1 = rotr_columns(x, 8);
    let r2 = rotr_columns(x, 16);
    let r3 = rotr_columns(x, 24);
    xtime(x ^ r1) ^ r1 ^ r2 ^ r3
}

/// AES-256 with 14 rounds (60 expanded 32-bit words, 15 round keys).
#[derive(Clone)]
pub struct Aes256 {
    round_keys: [u128; 15],
}

impl Aes256 {
    pub fn new(key: &[u8; 32]) -> Self {
        let mut w = [0u32; 60];
        for (i, word) in w.iter_mut().take(8).enumerate() {
            *word = u32::from_le_bytes([key[4 * i], key[4 * i + 1], key[4 * i + 2], key[4 * i + 3]]);
        }
        let mut rcon = 1u8;
        for i in 8..60 {
            let mut t = w[i - 1];
            if i % 8 == 0 {
                t = (sub_bytes(u128::from(t.rotate_right(8))) as u32) ^ u32::from(rcon);
                rcon = (rcon << 1) ^ if rcon & 0x80 != 0 { 0x1b } else { 0 };
            } else if i % 8 == 4 {
                t = sub_bytes(u128::from(t)) as u32;
            }
            w[i] = w[i - 8] ^ t;
        }
        let mut round_keys = [0u128; 15];
        for (r, rk) in round_keys.iter_mut().enumerate() {
            *rk = (0..4).fold(0u128, |acc, c| acc | (u128::from(w[r * 4 + c]) << (32 * c)));
        }
        Self { round_keys }
    }

    pub fn encrypt_block(&self, block: &[u8; 16]) -> [u8; 16] {
        let mut s = u128::from_le_bytes(*block) ^ self.round_keys[0];
        for round in 1..14 {
            s = mix_columns(shift_rows(sub_bytes(s))) ^ self.round_keys[round];
        }
        s = shift_rows(sub_bytes(s)) ^ self.round_keys[14];
        s.to_le_bytes()
    }
}

fn ghash_mul(mut x: u128, mut v: u128) -> u128 {
    const R: u128 = 0xe1 << 120;
    let mut product = 0u128;
    for _ in 0..128 {
        product ^= v & 0u128.wrapping_sub(x >> 127);
        x <<= 1;
        v = (v >> 1) ^ (R & 0u128.wrapping_sub(v & 1));
    }
    product
}

pub type Aes256GcmBackend = crate::crypto::AesGcmBackend<15>;

/// AES-256-GCM with 96-bit nonces and 128-bit tags (NIST SP 800-38D).
#[derive(Clone)]
pub struct Aes256Gcm {
    aes: Aes256,
    h: u128,
    pub(crate) backend: Option<Aes256GcmBackend>,
}

impl Aes256Gcm {
    pub fn new(key: &[u8; 32]) -> Self {
        let aes = Aes256::new(key);
        let h = u128::from_be_bytes(aes.encrypt_block(&[0; 16]));
        Self { aes, h, backend: None }
    }

    pub fn set_backend(&mut self, backend: Aes256GcmBackend) {
        self.backend = Some(backend);
    }

    fn counter(nonce: &[u8; 12], n: u32) -> [u8; 16] {
        let mut block = [0u8; 16];
        block[..12].copy_from_slice(nonce);
        block[12..].copy_from_slice(&n.to_be_bytes());
        block
    }

    fn ctr_xor(&self, nonce: &[u8; 12], data: &mut [u8]) {
        for (i, chunk) in data.chunks_mut(16).enumerate() {
            let pad = self.aes.encrypt_block(&Self::counter(nonce, 2 + i as u32));
            for (b, p) in chunk.iter_mut().zip(pad) {
                *b ^= p;
            }
        }
    }

    fn tag(&self, nonce: &[u8; 12], aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
        let mut hash = 0u128;
        for input in [aad, ciphertext] {
            for chunk in input.chunks(16) {
                let mut block = [0u8; 16];
                block[..chunk.len()].copy_from_slice(chunk);
                hash = ghash_mul(hash ^ u128::from_be_bytes(block), self.h);
            }
        }
        let lengths = (u128::from(aad.len() as u64 * 8) << 64) | u128::from(ciphertext.len() as u64 * 8);
        hash = ghash_mul(hash ^ lengths, self.h);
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

pub fn aes256_gcm_seal(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], plain: &[u8], out: &mut Vec<u8>) {
    Aes256Gcm::new(key).seal(nonce, aad, plain, out);
}

pub fn aes256_gcm_open(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], sealed: &[u8], out: &mut Vec<u8>) -> bool {
    Aes256Gcm::new(key).open(nonce, aad, sealed, out)
}

// =============================================================================================
// ChaCha20, HChaCha20, Poly1305, ChaCha20-Poly1305 (RFC 8439), XChaCha20-Poly1305
// =============================================================================================

const CHACHA_CONSTANTS: [u32; 4] = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574];

#[inline(always)]
fn quarter_round(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(7);
}

fn chacha_rounds(state: &mut [u32; 16]) {
    for _ in 0..10 {
        quarter_round(state, 0, 4, 8, 12);
        quarter_round(state, 1, 5, 9, 13);
        quarter_round(state, 2, 6, 10, 14);
        quarter_round(state, 3, 7, 11, 15);
        quarter_round(state, 0, 5, 10, 15);
        quarter_round(state, 1, 6, 11, 12);
        quarter_round(state, 2, 7, 8, 13);
        quarter_round(state, 3, 4, 9, 14);
    }
}

fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let mut init = [0u32; 16];
    init[..4].copy_from_slice(&CHACHA_CONSTANTS);
    for i in 0..8 {
        let o = i * 4;
        init[4 + i] = u32::from_le_bytes([key[o], key[o + 1], key[o + 2], key[o + 3]]);
    }
    init[12] = counter;
    for i in 0..3 {
        let o = i * 4;
        init[13 + i] = u32::from_le_bytes([nonce[o], nonce[o + 1], nonce[o + 2], nonce[o + 3]]);
    }
    let mut working = init;
    chacha_rounds(&mut working);
    let mut out = [0u8; 64];
    for i in 0..16 {
        let w = working[i].wrapping_add(init[i]);
        out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    out
}

fn chacha20_xor(key: &[u8; 32], mut counter: u32, nonce: &[u8; 12], data: &mut [u8]) {
    for chunk in data.chunks_mut(64) {
        let block = chacha20_block(key, counter, nonce);
        for (b, k) in chunk.iter_mut().zip(block) {
            *b ^= k;
        }
        counter = counter.wrapping_add(1);
    }
}

/// HChaCha20 subkey derivation (draft-irtf-cfrg-xchacha §2.2).
pub fn hchacha20(key: &[u8; 32], nonce16: &[u8; 16]) -> [u8; 32] {
    let mut state = [0u32; 16];
    state[..4].copy_from_slice(&CHACHA_CONSTANTS);
    for i in 0..8 {
        let o = i * 4;
        state[4 + i] = u32::from_le_bytes([key[o], key[o + 1], key[o + 2], key[o + 3]]);
    }
    for i in 0..4 {
        let o = i * 4;
        state[12 + i] = u32::from_le_bytes([nonce16[o], nonce16[o + 1], nonce16[o + 2], nonce16[o + 3]]);
    }
    chacha_rounds(&mut state);
    let mut out = [0u8; 32];
    for i in 0..4 {
        out[i * 4..i * 4 + 4].copy_from_slice(&state[i].to_le_bytes());
        out[16 + i * 4..20 + i * 4].copy_from_slice(&state[12 + i].to_le_bytes());
    }
    out
}

/// Constant-time Poly1305 (RFC 8439 §2.5) using five 26-bit limbs.
struct Poly1305 {
    r: [u64; 5],
    s: [u64; 4],
    pad: [u64; 4],
    h: [u64; 5],
    buf: [u8; 16],
    buf_len: usize,
}

impl Poly1305 {
    fn new(key: &[u8; 32]) -> Self {
        let t0 = u32::from_le_bytes(key[0..4].try_into().unwrap()) as u64;
        let t1 = u32::from_le_bytes(key[4..8].try_into().unwrap()) as u64;
        let t2 = u32::from_le_bytes(key[8..12].try_into().unwrap()) as u64;
        let t3 = u32::from_le_bytes(key[12..16].try_into().unwrap()) as u64;
        let r0 = t0 & 0x03ff_ffff;
        let r1 = ((t0 >> 26) | (t1 << 6)) & 0x03ff_ff03;
        let r2 = ((t1 >> 20) | (t2 << 12)) & 0x03ff_c0ff;
        let r3 = ((t2 >> 14) | (t3 << 18)) & 0x03f0_3fff;
        let r4 = (t3 >> 8) & 0x000f_ffff;
        let pad = [
            u32::from_le_bytes(key[16..20].try_into().unwrap()) as u64,
            u32::from_le_bytes(key[20..24].try_into().unwrap()) as u64,
            u32::from_le_bytes(key[24..28].try_into().unwrap()) as u64,
            u32::from_le_bytes(key[28..32].try_into().unwrap()) as u64,
        ];
        Self {
            r: [r0, r1, r2, r3, r4],
            s: [r1 * 5, r2 * 5, r3 * 5, r4 * 5],
            pad,
            h: [0; 5],
            buf: [0; 16],
            buf_len: 0,
        }
    }

    fn block(&mut self, msg: &[u8; 16], hibit: u64) {
        let t0 = u32::from_le_bytes(msg[0..4].try_into().unwrap()) as u64;
        let t1 = u32::from_le_bytes(msg[4..8].try_into().unwrap()) as u64;
        let t2 = u32::from_le_bytes(msg[8..12].try_into().unwrap()) as u64;
        let t3 = u32::from_le_bytes(msg[12..16].try_into().unwrap()) as u64;
        let h0 = self.h[0] + (t0 & 0x03ff_ffff);
        let h1 = self.h[1] + (((t0 >> 26) | (t1 << 6)) & 0x03ff_ffff);
        let h2 = self.h[2] + (((t1 >> 20) | (t2 << 12)) & 0x03ff_ffff);
        let h3 = self.h[3] + (((t2 >> 14) | (t3 << 18)) & 0x03ff_ffff);
        let h4 = self.h[4] + (t3 >> 8) + hibit;

        let [r0, r1, r2, r3, r4] = self.r;
        let [s1, s2, s3, s4] = self.s;
        let d0 = h0 * r0 + h1 * s4 + h2 * s3 + h3 * s2 + h4 * s1;
        let mut d1 = h0 * r1 + h1 * r0 + h2 * s4 + h3 * s3 + h4 * s2;
        let mut d2 = h0 * r2 + h1 * r1 + h2 * r0 + h3 * s4 + h4 * s3;
        let mut d3 = h0 * r3 + h1 * r2 + h2 * r1 + h3 * r0 + h4 * s4;
        let mut d4 = h0 * r4 + h1 * r3 + h2 * r2 + h3 * r1 + h4 * r0;

        let mut c = d0 >> 26;
        let mut h0 = d0 & 0x03ff_ffff;
        d1 += c;
        c = d1 >> 26;
        let mut h1 = d1 & 0x03ff_ffff;
        d2 += c;
        c = d2 >> 26;
        let h2 = d2 & 0x03ff_ffff;
        d3 += c;
        c = d3 >> 26;
        let h3 = d3 & 0x03ff_ffff;
        d4 += c;
        c = d4 >> 26;
        let h4 = d4 & 0x03ff_ffff;
        h0 += c * 5;
        c = h0 >> 26;
        h0 &= 0x03ff_ffff;
        h1 += c;
        self.h = [h0, h1, h2, h3, h4];
    }

    fn update(&mut self, mut data: &[u8]) {
        if self.buf_len > 0 {
            let take = data.len().min(16 - self.buf_len);
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 16 {
                let b = self.buf;
                self.block(&b, 1 << 24);
                self.buf_len = 0;
            }
        }
        let mut chunks = data.chunks_exact(16);
        for chunk in &mut chunks {
            self.block(chunk.try_into().unwrap(), 1 << 24);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    fn pad16(&mut self) {
        if self.buf_len > 0 {
            self.buf[self.buf_len..].fill(0);
            let b = self.buf;
            self.block(&b, 1 << 24);
            self.buf_len = 0;
        }
    }

    fn finalize(mut self) -> [u8; 16] {
        if self.buf_len > 0 {
            self.buf[self.buf_len] = 1;
            self.buf[self.buf_len + 1..].fill(0);
            let b = self.buf;
            self.block(&b, 0);
        }
        let [mut h0, mut h1, mut h2, mut h3, mut h4] = self.h;
        let mut c = h1 >> 26;
        h1 &= 0x03ff_ffff;
        h2 += c;
        c = h2 >> 26;
        h2 &= 0x03ff_ffff;
        h3 += c;
        c = h3 >> 26;
        h3 &= 0x03ff_ffff;
        h4 += c;
        c = h4 >> 26;
        h4 &= 0x03ff_ffff;
        h0 += c * 5;
        c = h0 >> 26;
        h0 &= 0x03ff_ffff;
        h1 += c;

        // Compute g = h + 5 - 2^130; if g >= 0 (no borrow), select g.
        let mut g0 = h0 + 5;
        c = g0 >> 26;
        g0 &= 0x03ff_ffff;
        let mut g1 = h1 + c;
        c = g1 >> 26;
        g1 &= 0x03ff_ffff;
        let mut g2 = h2 + c;
        c = g2 >> 26;
        g2 &= 0x03ff_ffff;
        let mut g3 = h3 + c;
        c = g3 >> 26;
        g3 &= 0x03ff_ffff;
        let g4 = h4.wrapping_add(c).wrapping_sub(1 << 26);

        let mask = (g4 >> 63).wrapping_sub(1); // all-1s if g4 >= 0, 0 if g4 < 0
        h0 = (h0 & !mask) | (g0 & mask);
        h1 = (h1 & !mask) | (g1 & mask);
        h2 = (h2 & !mask) | (g2 & mask);
        h3 = (h3 & !mask) | (g3 & mask);
        h4 = (h4 & !mask) | (g4 & mask);

        let f0 = ((h0) | (h1 << 26)) & 0xffff_ffff;
        let f1 = ((h1 >> 6) | (h2 << 20)) & 0xffff_ffff;
        let f2 = ((h2 >> 12) | (h3 << 14)) & 0xffff_ffff;
        let f3 = ((h3 >> 18) | (h4 << 8)) & 0xffff_ffff;

        let mut f = f0 + self.pad[0];
        let w0 = f as u32;
        f = f1 + self.pad[1] + (f >> 32);
        let w1 = f as u32;
        f = f2 + self.pad[2] + (f >> 32);
        let w2 = f as u32;
        f = f3 + self.pad[3] + (f >> 32);
        let w3 = f as u32;

        let mut tag = [0u8; 16];
        tag[0..4].copy_from_slice(&w0.to_le_bytes());
        tag[4..8].copy_from_slice(&w1.to_le_bytes());
        tag[8..12].copy_from_slice(&w2.to_le_bytes());
        tag[12..16].copy_from_slice(&w3.to_le_bytes());
        tag
    }
}

fn poly1305_aead_tag(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], ct: &[u8]) -> [u8; 16] {
    let otk_block = chacha20_block(key, 0, nonce);
    let otk: &[u8; 32] = otk_block[..32].try_into().unwrap();
    let mut mac = Poly1305::new(otk);
    mac.update(aad);
    mac.pad16();
    mac.update(ct);
    mac.pad16();
    mac.update(&(aad.len() as u64).to_le_bytes());
    mac.update(&(ct.len() as u64).to_le_bytes());
    mac.finalize()
}

/// RFC 8439 ChaCha20-Poly1305 AEAD.
#[derive(Clone)]
pub struct ChaCha20Poly1305 {
    key: [u8; 32],
}

impl ChaCha20Poly1305 {
    pub fn new(key: &[u8; 32]) -> Self {
        Self { key: *key }
    }

    pub fn seal(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], pt: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(pt.len() + 16);
        Self::new(key).seal_into(nonce, aad, pt, &mut out);
        out
    }

    pub fn open(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(sealed.len().saturating_sub(16));
        Self::new(key).open_into(nonce, aad, sealed, &mut out).then_some(out)
    }

    pub fn seal_into(&self, nonce: &[u8; 12], aad: &[u8], pt: &[u8], out: &mut Vec<u8>) {
        let start = out.len();
        out.extend_from_slice(pt);
        let tag = self.seal_in_place(nonce, aad, &mut out[start..]);
        out.extend_from_slice(&tag);
    }

    pub(crate) fn seal_in_place(&self, nonce: &[u8; 12], aad: &[u8], data: &mut [u8]) -> [u8; 16] {
        chacha20_xor(&self.key, 1, nonce, data);
        poly1305_aead_tag(&self.key, nonce, aad, data)
    }

    pub fn open_into(&self, nonce: &[u8; 12], aad: &[u8], sealed: &[u8], out: &mut Vec<u8>) -> bool {
        let Some(split) = sealed.len().checked_sub(16) else { return false };
        let (ct, tag) = sealed.split_at(split);
        if !constant_time_eq(&poly1305_aead_tag(&self.key, nonce, aad, ct), tag) {
            return false;
        }
        let start = out.len();
        out.extend_from_slice(ct);
        chacha20_xor(&self.key, 1, nonce, &mut out[start..]);
        true
    }
}

/// XChaCha20-Poly1305 (24-byte nonce; used for WireGuard Cookie Reply).
pub struct XChaCha20Poly1305;

impl XChaCha20Poly1305 {
    pub fn seal(key: &[u8; 32], nonce: &[u8; 24], aad: &[u8], pt: &[u8]) -> Vec<u8> {
        let subkey = hchacha20(key, nonce[..16].try_into().unwrap());
        let mut ietf_nonce = [0u8; 12];
        ietf_nonce[4..12].copy_from_slice(&nonce[16..24]);
        ChaCha20Poly1305::seal(&subkey, &ietf_nonce, aad, pt)
    }

    pub fn open(key: &[u8; 32], nonce: &[u8; 24], aad: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
        let subkey = hchacha20(key, nonce[..16].try_into().unwrap());
        let mut ietf_nonce = [0u8; 12];
        ietf_nonce[4..12].copy_from_slice(&nonce[16..24]);
        ChaCha20Poly1305::open(&subkey, &ietf_nonce, aad, sealed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex<const N: usize>(s: &str) -> [u8; N] {
        let b: Vec<u8> = s.bytes().filter(|c| !c.is_ascii_whitespace()).collect();
        assert_eq!(b.len(), N * 2);
        core::array::from_fn(|i| u8::from_str_radix(core::str::from_utf8(&b[2 * i..2 * i + 2]).unwrap(), 16).unwrap())
    }

    fn hex_vec(s: &str) -> Vec<u8> {
        let b: Vec<u8> = s.bytes().filter(|c| !c.is_ascii_whitespace()).collect();
        assert_eq!(b.len() % 2, 0);
        (0..b.len() / 2)
            .map(|i| u8::from_str_radix(core::str::from_utf8(&b[2 * i..2 * i + 2]).unwrap(), 16).unwrap())
            .collect()
    }

    #[test]
    fn aead_ext_kat_aes256gcm_chacha20_xchacha20() {
        // FIPS 197 C.3 AES-256 single block.
        let aes = Aes256::new(&hex::<32>(
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
        ));
        assert_eq!(
            aes.encrypt_block(&hex::<16>("00112233445566778899aabbccddeeff")),
            hex::<16>("8ea2b7ca516745bfeafc49904b496089")
        );

        // NIST SP 800-38D AES-256-GCM Test Case 15 & 16.
        let k256 = hex::<32>("feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308");
        let iv = hex::<12>("cafebabefacedbaddecaf888");
        let pt = hex_vec("d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39");
        let aad = hex_vec("feedfacedeadbeeffeedfacedeadbeefabaddad2");
        let exp_ct = hex_vec("522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662");
        let exp_tag = hex::<16>("76fc6ece0f4e1768cddf8853bb2d551b");
        let mut sealed = Vec::new();
        aes256_gcm_seal(&k256, &iv, &aad, &pt, &mut sealed);
        assert_eq!(&sealed[..exp_ct.len()], &exp_ct[..]);
        assert_eq!(&sealed[exp_ct.len()..], &exp_tag[..]);
        let mut opened = Vec::new();
        assert!(aes256_gcm_open(&k256, &iv, &aad, &sealed, &mut opened) && opened == pt);
        let mut bad = sealed.clone();
        bad[0] ^= 1;
        assert!(!aes256_gcm_open(&k256, &iv, &aad, &bad, &mut Vec::new()));
        let mut bad_tag = sealed.clone();
        *bad_tag.last_mut().unwrap() ^= 0x80;
        assert!(!aes256_gcm_open(&k256, &iv, &aad, &bad_tag, &mut Vec::new()));

        // RFC 8439 §2.8.2 ChaCha20-Poly1305 AEAD vector.
        let cc_key = hex::<32>("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f");
        let cc_nonce = hex::<12>("070000004041424344454647");
        let cc_aad = hex_vec("50515253c0c1c2c3c4c5c6c7");
        let cc_pt = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let cc_exp_ct = hex_vec(
            "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d63dbea45e8ca9671282fafb69da92728b1a71de0a9e060b2905d6a5b67ecd3b3692ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc3ff4def08e4b7a9de576d26586cec64b6116",
        );
        let cc_exp_tag = hex::<16>("1ae10b594f09e26a7e902ecbd0600691");
        let cc_sealed = ChaCha20Poly1305::seal(&cc_key, &cc_nonce, &cc_aad, cc_pt);
        assert_eq!(&cc_sealed[..cc_exp_ct.len()], &cc_exp_ct[..]);
        assert_eq!(&cc_sealed[cc_exp_ct.len()..], &cc_exp_tag[..]);
        assert_eq!(ChaCha20Poly1305::open(&cc_key, &cc_nonce, &cc_aad, &cc_sealed).as_deref(), Some(&cc_pt[..]));
        let mut cc_bad = cc_sealed.clone();
        cc_bad[10] ^= 1;
        assert!(ChaCha20Poly1305::open(&cc_key, &cc_nonce, &cc_aad, &cc_bad).is_none());

        // draft-irtf-cfrg-xchacha §2.2.1 HChaCha20 & §A.3.1 XChaCha20-Poly1305 vector.
        let h_key = hex::<32>("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f");
        let h_nonce = hex::<16>("000000090000004a0000000031415927");
        assert_eq!(
            hchacha20(&h_key, &h_nonce),
            hex::<32>("82413b4227b27bfed30e42508a877d73a0f9e4d58a74a853c12ec41326d3ecdc")
        );
        let x_nonce = hex::<24>("404142434445464748494a4b4c4d4e4f5051525354555657");
        let x_exp_ct = hex_vec(
            "bd6d179d3e83d43b9576579493c0e939572a1700252bfaccbed2902c21396cbb731c7f1b0b4aa6440bf3a82f4eda7e39ae64c6708c54c216cb96b72e1213b4522f8c9ba40db5d945b11b69b982c1bb9e3f3fac2bc369488f76b2383565d3fff921f9664c97637da9768812f615c68b13b52e",
        );
        let x_exp_tag = hex::<16>("c0875924c1c7987947deafd8780acf49");
        let x_sealed = XChaCha20Poly1305::seal(&cc_key, &x_nonce, &cc_aad, cc_pt);
        assert_eq!(&x_sealed[..x_exp_ct.len()], &x_exp_ct[..]);
        assert_eq!(&x_sealed[x_exp_ct.len()..], &x_exp_tag[..]);
        assert_eq!(XChaCha20Poly1305::open(&cc_key, &x_nonce, &cc_aad, &x_sealed).as_deref(), Some(&cc_pt[..]));
        let mut x_bad = x_sealed.clone();
        *x_bad.last_mut().unwrap() ^= 1;
        assert!(XChaCha20Poly1305::open(&cc_key, &x_nonce, &cc_aad, &x_bad).is_none());
    }
}
