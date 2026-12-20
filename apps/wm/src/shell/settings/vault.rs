#![forbid(unsafe_code)]
//! Pure-Rust authenticated local secret vault (`/store/vault.mkpv`).
//!
//! Zero external dependencies and `#![forbid(unsafe_code)]`:
//! - SHA-256 (FIPS 180-4)
//! - HMAC-SHA256 (RFC 2104)
//! - PBKDF2-HMAC-SHA256 (RFC 2898 / RFC 6070, default `200_000` iterations)
//! - ChaCha20 + Poly1305 AEAD (RFC 8439, 12-byte nonce, 16-byte tag)
//! - Constant-time tag verification, zeroization on `lock()` and `Drop`,
//!   exponential anti-bruteforce lockout, and idle auto-lock.

use core::hint::black_box;
use std::path::PathBuf;

use makepad_wm_api::os_settings::VaultStatus;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VaultLockState {
    #[default]
    Uninitialized,
    Locked {
        failed_attempts: u32,
        lockout_until_ms: u64,
    },
    Unlocked {
        unlocked_at_ms: u64,
        auto_lock_secs: u32,
        entry_count: u32,
    },
}

pub const VAULT_MAGIC: [u8; 5] = *b"MKPV1";
pub const VAULT_HEADER_LEN: usize = 5 + 16 + 4; // magic || salt || iterations (LE)
pub const VAULT_NONCE_LEN: usize = 12;
pub const VAULT_TAG_LEN: usize = 16;
pub const VAULT_DEFAULT_ITERATIONS: u32 = 200_000;
pub const VAULT_MAX_LOCKOUT_SECS: u64 = 300;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VaultError {
    EmptyPassphrase,
    AlreadyInitialized,
    Uninitialized,
    Locked,
    LockedOut { remaining_ms: u64 },
    InvalidPassphrase,
    CorruptBlob,
    Tampered,
}

impl core::fmt::Display for VaultError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::EmptyPassphrase => write!(f, "Passphrase cannot be empty"),
            Self::AlreadyInitialized => write!(f, "Vault is already initialized"),
            Self::Uninitialized => write!(f, "Vault has not been initialized yet"),
            Self::Locked => write!(f, "Vault is locked"),
            Self::LockedOut { remaining_ms } => {
                let secs = (*remaining_ms + 999) / 1000;
                write!(f, "Too many failed attempts; try again in {}s", secs)
            }
            Self::InvalidPassphrase => write!(f, "Incorrect passphrase"),
            Self::CorruptBlob => write!(f, "Vault file is malformed"),
            Self::Tampered => write!(f, "Vault authentication tag mismatch"),
        }
    }
}

/// Overwrite `buf` with zeros while inhibiting dead-store elimination.
pub fn zeroize(buf: &mut [u8]) {
    for slot in buf.iter_mut() {
        *slot = 0;
    }
    black_box(buf);
}

/// Constant-time 16-byte equality check (XOR fold).
pub fn ct_eq_16(a: &[u8; 16], b: &[u8; 16]) -> bool {
    let mut diff = 0u8;
    for i in 0..16 {
        diff |= a[i] ^ b[i];
    }
    black_box(diff) == 0
}

// ---------------------------------------------------------------------------
// SHA-256 (FIPS 180-4)
// ---------------------------------------------------------------------------

const SHA256_H0: [u32; 8] = [
    0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a,
    0x510e_527f, 0x9b05_688c, 0x1f83_d9ab, 0x5be0_cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5,
    0x3956_c25b, 0x59f1_11f1, 0x923f_82a4, 0xab1c_5ed5,
    0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3,
    0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174,
    0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc,
    0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da,
    0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7,
    0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967,
    0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13,
    0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85,
    0xa2bf_e8a1, 0xa81a_664b, 0xc24b_8b70, 0xc76c_51a3,
    0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070,
    0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5,
    0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
    0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208,
    0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2,
];

#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            state: SHA256_H0,
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let blk = self.buf;
                sha256_compress(&mut self.state, &blk);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut blk = [0u8; 64];
            blk.copy_from_slice(&data[..64]);
            sha256_compress(&mut self.state, &blk);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let blk = self.buf;
            sha256_compress(&mut self.state, &blk);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let blk = self.buf;
        sha256_compress(&mut self.state, &blk);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        zeroize(&mut self.buf);
        out
    }
}

fn sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([
            block[i * 4],
            block[i * 4 + 1],
            block[i * 4 + 2],
            block[i * 4 + 3],
        ]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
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

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize()
}

// ---------------------------------------------------------------------------
// HMAC-SHA256 & PBKDF2-HMAC-SHA256
// ---------------------------------------------------------------------------

fn hmac_precompute(key: &[u8]) -> (Sha256, Sha256) {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha256(key);
        k[..32].copy_from_slice(&hashed);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0u8; 64];
    let mut opad = [0u8; 64];
    for i in 0..64 {
        ipad[i] = k[i] ^ 0x36;
        opad[i] = k[i] ^ 0x5c;
    }
    let mut inner = Sha256::new();
    inner.update(&ipad);
    let mut outer = Sha256::new();
    outer.update(&opad);
    zeroize(&mut k);
    zeroize(&mut ipad);
    zeroize(&mut opad);
    (inner, outer)
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let (mut inner, mut outer) = hmac_precompute(key);
    inner.update(data);
    let inner_hash = inner.finalize();
    outer.update(&inner_hash);
    outer.finalize()
}

pub fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32, out: &mut [u8]) {
    if out.is_empty() || iterations == 0 {
        return;
    }
    let (inner_base, outer_base) = hmac_precompute(password);
    let mut block_idx = 1u32;
    let mut offset = 0usize;

    while offset < out.len() {
        let mut inner = inner_base.clone();
        inner.update(salt);
        inner.update(&block_idx.to_be_bytes());
        let mut outer = outer_base.clone();
        outer.update(&inner.finalize());
        let mut u = outer.finalize();
        let mut t = u;

        for _ in 1..iterations {
            let mut i_step = inner_base.clone();
            i_step.update(&u);
            let mut o_step = outer_base.clone();
            o_step.update(&i_step.finalize());
            u = o_step.finalize();
            for j in 0..32 {
                t[j] ^= u[j];
            }
        }

        let take = (out.len() - offset).min(32);
        out[offset..offset + take].copy_from_slice(&t[..take]);
        zeroize(&mut u);
        zeroize(&mut t);
        offset += take;
        block_idx = block_idx.wrapping_add(1);
    }
}

// ---------------------------------------------------------------------------
// ChaCha20 + Poly1305 AEAD (RFC 8439)
// ---------------------------------------------------------------------------

#[inline]
fn quarter_round(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] ^= s[a];
    s[d] = s[d].rotate_left(16);

    s[c] = s[c].wrapping_add(s[d]);
    s[b] ^= s[c];
    s[b] = s[b].rotate_left(12);

    s[a] = s[a].wrapping_add(s[b]);
    s[d] ^= s[a];
    s[d] = s[d].rotate_left(8);

    s[c] = s[c].wrapping_add(s[d]);
    s[b] ^= s[c];
    s[b] = s[b].rotate_left(7);
}

pub fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let mut initial = [0u32; 16];
    initial[0] = 0x6170_7865;
    initial[1] = 0x3320_646e;
    initial[2] = 0x7962_2d32;
    initial[3] = 0x6b20_6574;
    for i in 0..8 {
        initial[4 + i] = u32::from_le_bytes([
            key[i * 4],
            key[i * 4 + 1],
            key[i * 4 + 2],
            key[i * 4 + 3],
        ]);
    }
    initial[12] = counter;
    for i in 0..3 {
        initial[13 + i] = u32::from_le_bytes([
            nonce[i * 4],
            nonce[i * 4 + 1],
            nonce[i * 4 + 2],
            nonce[i * 4 + 3],
        ]);
    }

    let mut work = initial;
    for _ in 0..10 {
        quarter_round(&mut work, 0, 4, 8, 12);
        quarter_round(&mut work, 1, 5, 9, 13);
        quarter_round(&mut work, 2, 6, 10, 14);
        quarter_round(&mut work, 3, 7, 11, 15);
        quarter_round(&mut work, 0, 5, 10, 15);
        quarter_round(&mut work, 1, 6, 11, 12);
        quarter_round(&mut work, 2, 7, 8, 13);
        quarter_round(&mut work, 3, 4, 9, 14);
    }

    let mut out = [0u8; 64];
    for i in 0..16 {
        let w = work[i].wrapping_add(initial[i]);
        out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    out
}

pub fn chacha20_xor(key: &[u8; 32], mut counter: u32, nonce: &[u8; 12], data: &mut [u8]) {
    for chunk in data.chunks_mut(64) {
        let mut ks = chacha20_block(key, counter, nonce);
        for (dst, &k) in chunk.iter_mut().zip(ks.iter()) {
            *dst ^= k;
        }
        zeroize(&mut ks);
        counter = counter.wrapping_add(1);
    }
}

pub fn poly1305_mac(otk: &[u8; 32], msg: &[u8]) -> [u8; 16] {
    let mut r_bytes = [0u8; 16];
    r_bytes.copy_from_slice(&otk[0..16]);
    r_bytes[3] &= 15;
    r_bytes[7] &= 15;
    r_bytes[11] &= 15;
    r_bytes[15] &= 15;
    r_bytes[4] &= 252;
    r_bytes[8] &= 252;
    r_bytes[12] &= 252;

    let r_u128 = u128::from_le_bytes(r_bytes);
    let r0 = r_u128 & 0x3ff_ffff;
    let r1 = (r_u128 >> 26) & 0x3ff_ffff;
    let r2 = (r_u128 >> 52) & 0x3ff_ffff;
    let r3 = (r_u128 >> 78) & 0x3ff_ffff;
    let r4 = (r_u128 >> 104) & 0x3ff_ffff;

    let s1 = r1 * 5;
    let s2 = r2 * 5;
    let s3 = r3 * 5;
    let s4 = r4 * 5;

    let (mut h0, mut h1, mut h2, mut h3, mut h4) = (0u128, 0u128, 0u128, 0u128, 0u128);

    for chunk in msg.chunks(16) {
        let mut blk = [0u8; 17];
        blk[..chunk.len()].copy_from_slice(chunk);
        blk[chunk.len()] = 1;
        let lo = u128::from_le_bytes([
            blk[0], blk[1], blk[2], blk[3], blk[4], blk[5], blk[6], blk[7],
            blk[8], blk[9], blk[10], blk[11], blk[12], blk[13], blk[14], blk[15],
        ]);
        let hi = blk[16] as u128;

        h0 += lo & 0x3ff_ffff;
        h1 += (lo >> 26) & 0x3ff_ffff;
        h2 += (lo >> 52) & 0x3ff_ffff;
        h3 += (lo >> 78) & 0x3ff_ffff;
        h4 += (lo >> 104) | (hi << 24);

        let d0 = h0 * r0 + h1 * s4 + h2 * s3 + h3 * s2 + h4 * s1;
        let d1 = h0 * r1 + h1 * r0 + h2 * s4 + h3 * s3 + h4 * s2;
        let d2 = h0 * r2 + h1 * r1 + h2 * r0 + h3 * s4 + h4 * s3;
        let d3 = h0 * r3 + h1 * r2 + h2 * r1 + h3 * r0 + h4 * s4;
        let d4 = h0 * r4 + h1 * r3 + h2 * r2 + h3 * r1 + h4 * r0;

        let mut c = d0 >> 26;
        h0 = d0 & 0x3ff_ffff;
        let d1 = d1 + c;
        c = d1 >> 26;
        h1 = d1 & 0x3ff_ffff;
        let d2 = d2 + c;
        c = d2 >> 26;
        h2 = d2 & 0x3ff_ffff;
        let d3 = d3 + c;
        c = d3 >> 26;
        h3 = d3 & 0x3ff_ffff;
        let d4 = d4 + c;
        c = d4 >> 26;
        h4 = d4 & 0x3ff_ffff;
        h0 += c * 5;
        c = h0 >> 26;
        h0 &= 0x3ff_ffff;
        h1 += c;
    }

    // Final full reduction modulo 2^130 - 5.
    let mut c = h1 >> 26;
    h1 &= 0x3ff_ffff;
    h2 += c;
    c = h2 >> 26;
    h2 &= 0x3ff_ffff;
    h3 += c;
    c = h3 >> 26;
    h3 &= 0x3ff_ffff;
    h4 += c;
    c = h4 >> 26;
    h4 &= 0x3ff_ffff;
    h0 += c * 5;
    c = h0 >> 26;
    h0 &= 0x3ff_ffff;
    h1 += c;

    let mut g0 = h0 + 5;
    c = g0 >> 26;
    g0 &= 0x3ff_ffff;
    let mut g1 = h1 + c;
    c = g1 >> 26;
    g1 &= 0x3ff_ffff;
    let mut g2 = h2 + c;
    c = g2 >> 26;
    g2 &= 0x3ff_ffff;
    let mut g3 = h3 + c;
    c = g3 >> 26;
    g3 &= 0x3ff_ffff;
    let g4_full = h4 + c;
    let mask = (g4_full >> 26).wrapping_neg();
    let g4 = g4_full & 0x3ff_ffff;

    h0 = (h0 & !mask) | (g0 & mask);
    h1 = (h1 & !mask) | (g1 & mask);
    h2 = (h2 & !mask) | (g2 & mask);
    h3 = (h3 & !mask) | (g3 & mask);
    h4 = (h4 & !mask) | (g4 & mask);

    let h_u128 = h0 | (h1 << 26) | (h2 << 52) | (h3 << 78) | (h4 << 104);
    let mut s_bytes = [0u8; 16];
    s_bytes.copy_from_slice(&otk[16..32]);
    let s_u128 = u128::from_le_bytes(s_bytes);
    zeroize(&mut r_bytes);
    zeroize(&mut s_bytes);
    h_u128.wrapping_add(s_u128).to_le_bytes()
}

fn poly1305_aead_tag(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
    let mut blk0 = chacha20_block(key, 0, nonce);
    let mut otk = [0u8; 32];
    otk.copy_from_slice(&blk0[..32]);
    zeroize(&mut blk0);

    let aad_pad = (16 - (aad.len() % 16)) % 16;
    let ct_pad = (16 - (ciphertext.len() % 16)) % 16;
    let mut mac_input = Vec::with_capacity(aad.len() + aad_pad + ciphertext.len() + ct_pad + 16);
    mac_input.extend_from_slice(aad);
    mac_input.resize(mac_input.len() + aad_pad, 0);
    mac_input.extend_from_slice(ciphertext);
    mac_input.resize(mac_input.len() + ct_pad, 0);
    mac_input.extend_from_slice(&(aad.len() as u64).to_le_bytes());
    mac_input.extend_from_slice(&(ciphertext.len() as u64).to_le_bytes());

    let tag = poly1305_mac(&otk, &mac_input);
    zeroize(&mut otk);
    tag
}

pub fn chacha20_poly1305_seal(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    plaintext: &[u8],
) -> (Vec<u8>, [u8; 16]) {
    let mut ciphertext = plaintext.to_vec();
    chacha20_xor(key, 1, nonce, &mut ciphertext);
    let tag = poly1305_aead_tag(key, nonce, aad, &ciphertext);
    (ciphertext, tag)
}

pub fn chacha20_poly1305_open(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    ciphertext: &[u8],
    tag: &[u8; 16],
) -> Result<Vec<u8>, VaultError> {
    let expected = poly1305_aead_tag(key, nonce, aad, ciphertext);
    if !ct_eq_16(&expected, tag) {
        return Err(VaultError::Tampered);
    }
    let mut plaintext = ciphertext.to_vec();
    chacha20_xor(key, 1, nonce, &mut plaintext);
    Ok(plaintext)
}

// ---------------------------------------------------------------------------
// VaultManager (/store/vault.mkpv)
// ---------------------------------------------------------------------------

pub struct VaultManager {
    state: VaultLockState,
    master_key: Option<[u8; 32]>,
    sealed_blob: Option<Vec<u8>>,
    auto_lock_secs: u32,
}

impl VaultManager {
    pub fn new(sealed_blob: Option<Vec<u8>>, auto_lock_secs: u32) -> Self {
        let state = if sealed_blob.is_some() {
            VaultLockState::Locked {
                failed_attempts: 0,
                lockout_until_ms: 0,
            }
        } else {
            VaultLockState::Uninitialized
        };
        Self {
            state,
            master_key: None,
            sealed_blob,
            auto_lock_secs: auto_lock_secs.max(1),
        }
    }

    pub fn state(&self) -> VaultLockState {
        self.state
    }

    pub fn sealed_blob(&self) -> Option<&[u8]> {
        self.sealed_blob.as_deref()
    }

    pub fn initialize(
        &mut self,
        passphrase: &str,
        salt: [u8; 16],
        nonce: [u8; 12],
        now_ms: u64,
    ) -> Result<Vec<u8>, VaultError> {
        self.initialize_with_iterations(passphrase, salt, nonce, VAULT_DEFAULT_ITERATIONS, now_ms)
    }

    pub fn initialize_with_iterations(
        &mut self,
        passphrase: &str,
        salt: [u8; 16],
        nonce: [u8; 12],
        iterations: u32,
        now_ms: u64,
    ) -> Result<Vec<u8>, VaultError> {
        if passphrase.is_empty() {
            return Err(VaultError::EmptyPassphrase);
        }
        if self.sealed_blob.is_some() {
            return Err(VaultError::AlreadyInitialized);
        }
        let iters = iterations.max(1);
        let mut key = [0u8; 32];
        pbkdf2_hmac_sha256(passphrase.as_bytes(), &salt, iters, &mut key);
        let blob = build_vault_blob(&key, salt, iters, nonce, &[]);
        self.master_key = Some(key);
        zeroize(&mut key);
        self.sealed_blob = Some(blob.clone());
        self.state = VaultLockState::Unlocked {
            unlocked_at_ms: now_ms,
            auto_lock_secs: self.auto_lock_secs,
            entry_count: 0,
        };
        Ok(blob)
    }

    pub fn unlock(&mut self, passphrase: &str, now_ms: u64) -> Result<(), VaultError> {
        if passphrase.is_empty() {
            return Err(VaultError::EmptyPassphrase);
        }
        let Some(blob) = self.sealed_blob.as_deref() else {
            return Err(VaultError::Uninitialized);
        };
        let (failed_attempts, lockout_until_ms) = match self.state {
            VaultLockState::Unlocked { .. } => return Ok(()),
            VaultLockState::Uninitialized => return Err(VaultError::Uninitialized),
            VaultLockState::Locked {
                failed_attempts,
                lockout_until_ms,
            } => (failed_attempts, lockout_until_ms),
        };
        if now_ms < lockout_until_ms {
            return Err(VaultError::LockedOut {
                remaining_ms: lockout_until_ms - now_ms,
            });
        }

        let parsed = parse_vault_blob(blob)?;
        let mut key = [0u8; 32];
        pbkdf2_hmac_sha256(passphrase.as_bytes(), &parsed.salt, parsed.iterations, &mut key);

        match chacha20_poly1305_open(&key, &parsed.nonce, parsed.aad, parsed.ciphertext, &parsed.tag)
        {
            Ok(mut plaintext) => {
                let entries = decode_entries(&plaintext);
                zeroize(&mut plaintext);
                let entries = entries?;
                self.master_key = Some(key);
                zeroize(&mut key);
                self.state = VaultLockState::Unlocked {
                    unlocked_at_ms: now_ms,
                    auto_lock_secs: self.auto_lock_secs,
                    entry_count: entries.len() as u32,
                };
                Ok(())
            }
            Err(_) => {
                zeroize(&mut key);
                let next_attempts = failed_attempts.saturating_add(1);
                let next_lockout = if next_attempts >= 3 {
                    let shift = (next_attempts - 2).min(9);
                    let secs = (1u64 << shift).min(VAULT_MAX_LOCKOUT_SECS);
                    now_ms.saturating_add(secs * 1000)
                } else {
                    0
                };
                self.state = VaultLockState::Locked {
                    failed_attempts: next_attempts,
                    lockout_until_ms: next_lockout,
                };
                Err(VaultError::InvalidPassphrase)
            }
        }
    }

    pub fn lock(&mut self) {
        if let Some(mut key) = self.master_key.take() {
            zeroize(&mut key);
        }
        if self.sealed_blob.is_some() {
            let (failed_attempts, lockout_until_ms) = match self.state {
                VaultLockState::Locked {
                    failed_attempts,
                    lockout_until_ms,
                } => (failed_attempts, lockout_until_ms),
                _ => (0, 0),
            };
            self.state = VaultLockState::Locked {
                failed_attempts,
                lockout_until_ms,
            };
        } else {
            self.state = VaultLockState::Uninitialized;
        }
    }

    /// Returns `true` if the vault auto-locked due to inactivity timeout.
    pub fn tick(&mut self, now_ms: u64) -> bool {
        if let VaultLockState::Unlocked {
            unlocked_at_ms,
            auto_lock_secs,
            ..
        } = self.state
        {
            let elapsed = now_ms.saturating_sub(unlocked_at_ms);
            if elapsed >= (auto_lock_secs as u64) * 1000 {
                self.lock();
                return true;
            }
        }
        false
    }

    pub fn seal_entries(
        &mut self,
        entries: &[(String, String)],
        nonce: [u8; 12],
    ) -> Result<Vec<u8>, VaultError> {
        let Some(key) = self.master_key else {
            return Err(VaultError::Locked);
        };
        let Some(existing) = self.sealed_blob.as_deref() else {
            return Err(VaultError::Uninitialized);
        };
        let parsed = parse_vault_blob(existing)?;
        let blob = build_vault_blob(&key, parsed.salt, parsed.iterations, nonce, entries);
        self.sealed_blob = Some(blob.clone());
        if let VaultLockState::Unlocked {
            unlocked_at_ms,
            auto_lock_secs,
            ..
        } = self.state
        {
            self.state = VaultLockState::Unlocked {
                unlocked_at_ms,
                auto_lock_secs,
                entry_count: entries.len() as u32,
            };
        }
        Ok(blob)
    }

    pub fn open_entries(&self) -> Result<Vec<(String, String)>, VaultError> {
        let Some(key) = self.master_key.as_ref() else {
            return Err(VaultError::Locked);
        };
        let Some(blob) = self.sealed_blob.as_deref() else {
            return Err(VaultError::Uninitialized);
        };
        let parsed = parse_vault_blob(blob)?;
        let mut plaintext =
            chacha20_poly1305_open(key, &parsed.nonce, parsed.aad, parsed.ciphertext, &parsed.tag)?;
        let entries = decode_entries(&plaintext);
        zeroize(&mut plaintext);
        entries
    }

    /// Replace the sealed blob bytes directly (used by tamper tests and disk reload).
    pub fn replace_sealed_blob(&mut self, blob: Vec<u8>) {
        self.sealed_blob = Some(blob);
    }
}

impl Drop for VaultManager {
    fn drop(&mut self) {
        self.lock();
    }
}

struct ParsedBlob<'a> {
    aad: &'a [u8],
    salt: [u8; 16],
    iterations: u32,
    nonce: [u8; 12],
    ciphertext: &'a [u8],
    tag: [u8; 16],
}

fn build_vault_blob(
    key: &[u8; 32],
    salt: [u8; 16],
    iterations: u32,
    nonce: [u8; 12],
    entries: &[(String, String)],
) -> Vec<u8> {
    let mut header = [0u8; VAULT_HEADER_LEN];
    header[0..5].copy_from_slice(&VAULT_MAGIC);
    header[5..21].copy_from_slice(&salt);
    header[21..25].copy_from_slice(&iterations.to_le_bytes());

    let mut pt = encode_entries(entries);
    let (ct, tag) = chacha20_poly1305_seal(key, &nonce, &header, &pt);
    zeroize(&mut pt);

    let mut out = Vec::with_capacity(VAULT_HEADER_LEN + VAULT_NONCE_LEN + 4 + ct.len() + VAULT_TAG_LEN);
    out.extend_from_slice(&header);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&(ct.len() as u32).to_le_bytes());
    out.extend_from_slice(&ct);
    out.extend_from_slice(&tag);
    out
}

fn parse_vault_blob(blob: &[u8]) -> Result<ParsedBlob<'_>, VaultError> {
    let min_len = VAULT_HEADER_LEN + VAULT_NONCE_LEN + 4 + VAULT_TAG_LEN;
    if blob.len() < min_len || blob[0..5] != VAULT_MAGIC {
        return Err(VaultError::CorruptBlob);
    }
    let aad = &blob[0..VAULT_HEADER_LEN];
    let mut salt = [0u8; 16];
    salt.copy_from_slice(&blob[5..21]);
    let iterations = u32::from_le_bytes([blob[21], blob[22], blob[23], blob[24]]);
    if iterations == 0 {
        return Err(VaultError::CorruptBlob);
    }
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&blob[25..37]);
    let ct_len = u32::from_le_bytes([blob[37], blob[38], blob[39], blob[40]]) as usize;
    let ct_end = 41usize.checked_add(ct_len).ok_or(VaultError::CorruptBlob)?;
    if ct_end + VAULT_TAG_LEN != blob.len() {
        return Err(VaultError::CorruptBlob);
    }
    let ciphertext = &blob[41..ct_end];
    let mut tag = [0u8; 16];
    tag.copy_from_slice(&blob[ct_end..ct_end + VAULT_TAG_LEN]);
    Ok(ParsedBlob {
        aad,
        salt,
        iterations,
        nonce,
        ciphertext,
        tag,
    })
}

fn encode_entries(entries: &[(String, String)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (k, v) in entries {
        out.extend_from_slice(&(k.len() as u32).to_le_bytes());
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(&(v.len() as u32).to_le_bytes());
        out.extend_from_slice(v.as_bytes());
    }
    out
}

fn decode_entries(bytes: &[u8]) -> Result<Vec<(String, String)>, VaultError> {
    if bytes.len() < 4 {
        return Err(VaultError::CorruptBlob);
    }
    let count = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let mut pos = 4usize;
    let mut out = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        if pos + 4 > bytes.len() {
            return Err(VaultError::CorruptBlob);
        }
        let klen = u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]) as usize;
        pos += 4;
        if pos + klen + 4 > bytes.len() {
            return Err(VaultError::CorruptBlob);
        }
        let k = core::str::from_utf8(&bytes[pos..pos + klen])
            .map_err(|_| VaultError::CorruptBlob)?
            .to_string();
        pos += klen;
        let vlen = u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]) as usize;
        pos += 4;
        if pos + vlen > bytes.len() {
            return Err(VaultError::CorruptBlob);
        }
        let v = core::str::from_utf8(&bytes[pos..pos + vlen])
            .map_err(|_| VaultError::CorruptBlob)?
            .to_string();
        pos += vlen;
        out.push((k, v));
    }
    if pos != bytes.len() {
        return Err(VaultError::CorruptBlob);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------

/// Where MakepadOS keeps the sealed vault.
pub const VAULT_FILE: &str = "/store/vault.mkpv";
/// An unlocked vault locks itself after this long.
const AUTO_LOCK_SECS: u32 = 300;

/// The machine's vault, for System Settings: the sealed file in the store, unlocked (or set
/// up) with the passphrase typed into the settings window of this process, which hands the
/// words straight to `unlock`; they never travel.
pub struct SystemVault {
    manager: VaultManager,
    /// The sealed file; `None` on a machine that keeps no vault (no `/store`).
    file: Option<PathBuf>,
    /// Makes each salt and nonce this process draws different.
    draws: u64,
}

impl SystemVault {
    /// The vault at `file`, read when it exists; `None` keeps no vault.
    pub fn open(file: Option<PathBuf>) -> Self {
        let sealed = file.as_ref().and_then(|f| std::fs::read(f).ok());
        SystemVault { manager: VaultManager::new(sealed, AUTO_LOCK_SECS), file, draws: 0 }
    }

    /// MakepadOS's vault, where the machine has a store.
    pub fn system() -> Self {
        let has_store = std::path::Path::new(VAULT_FILE).parent().is_some_and(|store| store.is_dir());
        Self::open(has_store.then(|| PathBuf::from(VAULT_FILE)))
    }

    /// What System Settings shows; an idle vault locks itself first.
    pub fn status(&mut self, now_ms: u64) -> Option<VaultStatus> {
        self.file.as_ref()?;
        self.manager.tick(now_ms);
        Some(match self.manager.state() {
            VaultLockState::Uninitialized => VaultStatus::Uninitialized,
            VaultLockState::Locked { .. } => VaultStatus::Locked,
            VaultLockState::Unlocked { .. } => VaultStatus::Unlocked,
        })
    }

    /// Unlocks the vault with `passphrase`, or sets it up with it when there is none yet,
    /// clearing the words after.
    pub fn unlock(&mut self, passphrase: String, now_ms: u64) -> Result<(), String> {
        let Some(file) = self.file.clone() else { return Err("This desktop has no vault.".into()) };
        let result = match self.manager.state() {
            VaultLockState::Uninitialized => {
                let (salt, nonce) = (self.draw(now_ms), self.draw(now_ms));
                let mut salt16 = [0u8; 16];
                salt16.copy_from_slice(&salt[..16]);
                let mut nonce12 = [0u8; 12];
                nonce12.copy_from_slice(&nonce[..12]);
                self.manager
                    .initialize(&passphrase, salt16, nonce12, now_ms)
                    .map_err(|e| e.to_string())
                    .and_then(|blob| std::fs::write(&file, blob).map_err(|e| format!("The vault could not be saved: {e}")))
            }
            _ => self.manager.unlock(&passphrase, now_ms).map_err(|e| e.to_string()),
        };
        let mut words = passphrase.into_bytes();
        zeroize(&mut words);
        result
    }

    pub fn lock(&mut self) {
        self.manager.lock();
    }

    /// 32 bytes no other draw of this machine repeats: SHA-256 over the time, a counter and
    /// the process's randomly keyed hasher.
    fn draw(&mut self, now_ms: u64) -> [u8; 32] {
        use std::hash::{BuildHasher, Hasher};
        self.draws += 1;
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u64(now_ms);
        hasher.write_u64(self.draws);
        let mut seed = [0u8; 32];
        seed[..8].copy_from_slice(&hasher.finish().to_le_bytes());
        seed[8..16].copy_from_slice(&now_ms.to_le_bytes());
        seed[16..24].copy_from_slice(&self.draws.to_le_bytes());
        seed[24..].copy_from_slice(&std::process::id().to_le_bytes().repeat(2));
        sha256(&seed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chacha20_poly1305_and_pbkdf2_known_answers() {
        // RFC 8439 §2.8.2 ChaCha20-Poly1305 AEAD Known-Answer Test (Sunscreen).
        let key: [u8; 32] = [
            0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
            0x88, 0x89, 0x8a, 0x8b, 0x8c, 0x8d, 0x8e, 0x8f,
            0x90, 0x91, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97,
            0x98, 0x99, 0x9a, 0x9b, 0x9c, 0x9d, 0x9e, 0x9f,
        ];
        let nonce: [u8; 12] = [
            0x07, 0x00, 0x00, 0x00, 0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47,
        ];
        let aad: [u8; 12] = [
            0x50, 0x51, 0x52, 0x53, 0xc0, 0xc1, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7,
        ];
        let pt = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let expected_ct: [u8; 114] = [
            0xd3, 0x1a, 0x8d, 0x34, 0x64, 0x8e, 0x60, 0xdb, 0x7b, 0x86, 0xaf, 0xbc, 0x53, 0xef, 0x7e, 0xc2,
            0xa4, 0xad, 0xed, 0x51, 0x29, 0x6e, 0x08, 0xfe, 0xa9, 0xe2, 0xb5, 0xa7, 0x36, 0xee, 0x62, 0xd6,
            0x3d, 0xbe, 0xa4, 0x5e, 0x8c, 0xa9, 0x67, 0x12, 0x82, 0xfa, 0xfb, 0x69, 0xda, 0x92, 0x72, 0x8b,
            0x1a, 0x71, 0xde, 0x0a, 0x9e, 0x06, 0x0b, 0x29, 0x05, 0xd6, 0xa5, 0xb6, 0x7e, 0xcd, 0x3b, 0x36,
            0x92, 0xdd, 0xbd, 0x7f, 0x2d, 0x77, 0x8b, 0x8c, 0x98, 0x03, 0xae, 0xe3, 0x28, 0x09, 0x1b, 0x58,
            0xfa, 0xb3, 0x24, 0xe4, 0xfa, 0xd6, 0x75, 0x94, 0x55, 0x85, 0x80, 0x8b, 0x48, 0x31, 0xd7, 0xbc,
            0x3f, 0xf4, 0xde, 0xf0, 0x8e, 0x4b, 0x7a, 0x9d, 0xe5, 0x76, 0xd2, 0x65, 0x86, 0xce, 0xc6, 0x4b,
            0x61, 0x16,
        ];
        let expected_tag: [u8; 16] = [
            0x1a, 0xe1, 0x0b, 0x59, 0x4f, 0x09, 0xe2, 0x6a,
            0x7e, 0x90, 0x2e, 0xcb, 0xd0, 0x60, 0x06, 0x91,
        ];
        let (ct, tag) = chacha20_poly1305_seal(&key, &nonce, &aad, pt);
        assert_eq!(ct.as_slice(), expected_ct.as_slice());
        assert_eq!(tag, expected_tag);
        let opened = chacha20_poly1305_open(&key, &nonce, &aad, &ct, &tag).expect("AEAD open");
        assert_eq!(opened.as_slice(), pt);

        // RFC 7914 PBKDF2-HMAC-SHA256 KATs.
        let mut dk32 = [0u8; 32];
        pbkdf2_hmac_sha256(b"password", b"salt", 1, &mut dk32);
        assert_eq!(
            dk32,
            [
                0x12, 0x0f, 0xb6, 0xcf, 0xfc, 0xf8, 0xb3, 0x2c,
                0x43, 0xe7, 0x22, 0x52, 0x56, 0xc4, 0xf8, 0x37,
                0xa8, 0x65, 0x48, 0xc9, 0x2c, 0xcc, 0x35, 0x48,
                0x08, 0x05, 0x98, 0x7c, 0xb7, 0x0b, 0xe1, 0x7b,
            ]
        );
        pbkdf2_hmac_sha256(b"password", b"salt", 2, &mut dk32);
        assert_eq!(
            dk32,
            [
                0xae, 0x4d, 0x0c, 0x95, 0xaf, 0x6b, 0x46, 0xd3,
                0x2d, 0x0a, 0xdf, 0xf9, 0x28, 0xf0, 0x6d, 0xd0,
                0x2a, 0x30, 0x3f, 0x8e, 0xf3, 0xc2, 0x51, 0xdf,
                0xd6, 0xe2, 0xd8, 0x5a, 0x95, 0x47, 0x4c, 0x43,
            ]
        );
        pbkdf2_hmac_sha256(b"password", b"salt", 4096, &mut dk32);
        assert_eq!(
            dk32,
            [
                0xc5, 0xe4, 0x78, 0xd5, 0x92, 0x88, 0xc8, 0x41,
                0xaa, 0x53, 0x0d, 0xb6, 0x84, 0x5c, 0x4c, 0x8d,
                0x96, 0x28, 0x93, 0xa0, 0x01, 0xce, 0x4e, 0x11,
                0xa4, 0x96, 0x38, 0x73, 0xaa, 0x98, 0x13, 0x4a,
            ]
        );
        let mut dk40 = [0u8; 40];
        pbkdf2_hmac_sha256(
            b"passwordPASSWORDpassword",
            b"saltSALTsaltSALTsaltSALTsaltSALTsalt",
            4096,
            &mut dk40,
        );
        assert_eq!(
            dk40,
            [
                0x34, 0x8c, 0x89, 0xdb, 0xcb, 0xd3, 0x2b, 0x2f,
                0x32, 0xd8, 0x14, 0xb8, 0x11, 0x6e, 0x84, 0xcf,
                0x2b, 0x17, 0x34, 0x7e, 0xbc, 0x18, 0x00, 0x18,
                0x1c, 0x4e, 0x2a, 0x1f, 0xb8, 0xdd, 0x53, 0xe1,
                0xc6, 0x35, 0x51, 0x8c, 0x7d, 0xac, 0x47, 0xe9,
            ]
        );
    }

    #[test]
    fn vault_lifecycle_lockout_tamper_and_auto_lock() {
        let mut vm = VaultManager::new(None, 60);
        let salt = [0x42u8; 16];
        let nonce1 = [0x11u8; 12];
        let nonce2 = [0x22u8; 12];
        vm.initialize_with_iterations("correct-horse-battery", salt, nonce1, 1024, 1_000)
            .expect("init vault");
        let blob = vm
            .seal_entries(&[("wifi".into(), "secret123".into())], nonce2)
            .expect("seal entries");
        assert_eq!(
            vm.open_entries().expect("open entries"),
            vec![("wifi".into(), "secret123".into())]
        );

        // Lock clears master_key and rejects reads.
        vm.lock();
        assert_eq!(vm.open_entries(), Err(VaultError::Locked));

        // 3 wrong passphrases increment failed_attempts and trigger lockout (2^(3-2)=2s).
        assert_eq!(vm.unlock("wrong1", 2_000), Err(VaultError::InvalidPassphrase));
        assert_eq!(vm.unlock("wrong2", 2_100), Err(VaultError::InvalidPassphrase));
        assert_eq!(vm.unlock("wrong3", 2_200), Err(VaultError::InvalidPassphrase));
        assert_eq!(
            vm.state(),
            VaultLockState::Locked {
                failed_attempts: 3,
                lockout_until_ms: 4_200,
            }
        );
        assert!(matches!(
            vm.unlock("correct-horse-battery", 3_000),
            Err(VaultError::LockedOut { .. })
        ));

        // After lockout expires, correct passphrase unlocks cleanly.
        vm.unlock("correct-horse-battery", 4_200).expect("unlock after lockout");
        assert_eq!(
            vm.open_entries().expect("read after unlock"),
            vec![("wifi".into(), "secret123".into())]
        );

        // Tampered ciphertext byte fails open_entries.
        let mut bad_ct = blob.clone();
        bad_ct[41] ^= 0x01;
        vm.replace_sealed_blob(bad_ct);
        assert_eq!(vm.open_entries(), Err(VaultError::Tampered));

        // Tampered AAD header byte (salt) fails open_entries.
        let mut bad_aad = blob.clone();
        bad_aad[6] ^= 0x80;
        vm.replace_sealed_blob(bad_aad);
        assert_eq!(vm.open_entries(), Err(VaultError::Tampered));

        // Restore valid blob and verify auto-lock clears master_key after 60s.
        vm.replace_sealed_blob(blob);
        assert!(!vm.tick(4_200 + 59_999));
        assert!(vm.open_entries().is_ok());
        assert!(vm.tick(4_200 + 60_000));
        assert_eq!(vm.open_entries(), Err(VaultError::Locked));
    }

    /// System Settings sets the vault up with a passphrase, which saves it sealed; a new
    /// desktop reads it locked, and unlocks and locks it with the same words.
    #[test]
    fn the_system_vault_sets_up_saves_and_unlocks() {
        let dir = std::env::temp_dir().join(format!("wm-vault-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("vault.mkpv");
        let _ = std::fs::remove_file(&file);
        assert_eq!(SystemVault::open(None).status(0), None, "a machine without a store keeps no vault");
        assert!(SystemVault::open(None).unlock("words".into(), 0).is_err());

        let mut vault = SystemVault::open(Some(file.clone()));
        assert_eq!(vault.status(0), Some(VaultStatus::Uninitialized));
        assert_eq!(vault.unlock(String::new(), 0), Err(VaultError::EmptyPassphrase.to_string()));
        vault.unlock("river stone".into(), 1_000).expect("set up");
        assert_eq!(vault.status(1_000), Some(VaultStatus::Unlocked));
        let sealed = std::fs::read(&file).expect("saved sealed");
        assert!(sealed.starts_with(&VAULT_MAGIC));
        assert!(!sealed.windows(11).any(|w| w == b"river stone"));
        assert_eq!(vault.status(1_000 + AUTO_LOCK_SECS as u64 * 1000), Some(VaultStatus::Locked), "an idle vault locks itself");

        let mut again = SystemVault::open(Some(file.clone()));
        assert_eq!(again.status(0), Some(VaultStatus::Locked));
        assert_eq!(again.unlock("wrong".into(), 10), Err(VaultError::InvalidPassphrase.to_string()));
        again.unlock("river stone".into(), 20).expect("unlocks");
        assert_eq!(again.status(20), Some(VaultStatus::Unlocked));
        again.lock();
        assert_eq!(again.status(30), Some(VaultStatus::Locked));
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&dir);
    }
}
