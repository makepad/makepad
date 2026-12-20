use crate::{
    aead, ct_eq, rsa, KeyAlgorithm, KeyUsages, Result, RngFn, RsaAlgKind, StoredCryptoKey, SubtleEngine,
    ACCESS, DATA, OP, STREAM_CHUNK,
};
use std::borrow::Cow;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AesMode {
    Cbc,
    Ctr,
    Gcm,
    Kw,
    Ocb,
}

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

/// FIPS 197 byte-parallel rounds shared by all three key sizes.
pub(crate) struct Aes {
    round_keys: Vec<u128>,
}

impl Aes {
    pub(crate) fn new(key: &[u8]) -> Result<Self> {
        if !matches!(key.len(), 16 | 24 | 32) {
            return Err(DATA);
        }
        let nk = key.len() / 4;
        let rounds = nk + 6;
        let mut w = vec![0u32; 4 * (rounds + 1)];
        for (i, word) in w.iter_mut().take(nk).enumerate() {
            *word = u32::from_le_bytes([key[4 * i], key[4 * i + 1], key[4 * i + 2], key[4 * i + 3]]);
        }
        let mut rcon = 1u8;
        for i in nk..w.len() {
            let mut t = w[i - 1];
            if i % nk == 0 {
                // RotWord, then SubWord on four lanes, then the round constant.
                t = (sub_bytes(u128::from(t.rotate_right(8))) as u32) ^ u32::from(rcon);
                rcon = (rcon << 1) ^ if rcon & 0x80 != 0 { 0x1b } else { 0 };
            } else if nk == 8 && i % nk == 4 {
                t = sub_bytes(u128::from(t)) as u32;
            }
            w[i] = w[i - nk] ^ t;
        }
        let mut round_keys = vec![0u128; rounds + 1];
        for (r, key) in round_keys.iter_mut().enumerate() {
            *key = (0..4).fold(0u128, |acc, c| acc | u128::from(w[r * 4 + c]) << (32 * c));
        }
        Ok(Self { round_keys })
    }

    pub fn encrypt_block(&self, block: &[u8; 16]) -> [u8; 16] {
        let mut s = u128::from_le_bytes(*block) ^ self.round_keys[0];
        for round in 1..self.round_keys.len() - 1 {
            s = mix_columns(shift_rows(sub_bytes(s))) ^ self.round_keys[round];
        }
        s = shift_rows(sub_bytes(s)) ^ self.round_keys[self.round_keys.len() - 1];
        s.to_le_bytes()
    }

    pub fn decrypt_block(&self, block: &[u8; 16]) -> [u8; 16] {
        fn inv_affine(x: u128) -> u128 {
            rotl_lanes(x, 1) ^ rotl_lanes(x, 3) ^ rotl_lanes(x, 6) ^ lanes(0x05)
        }
        let mut s = u128::from_le_bytes(*block) ^ self.round_keys[self.round_keys.len() - 1];
        for round in (0..self.round_keys.len() - 1).rev() {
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

fn ghash(engine: &SubtleEngine, h: u128, aad: &[u8], data: &[u8]) -> Result<u128> {
    let mut acc = 0;
    for part in [aad, data] {
        // Only the last chunk of each part can have a partial block.
        for chunk in part.chunks(STREAM_CHUNK) {
            engine.check_active()?;
            for block in chunk.chunks(16) {
                let mut word = [0; 16];
                word[..block.len()].copy_from_slice(block);
                acc = ghash_mul(acc ^ u128::from_be_bytes(word), h);
            }
        }
    }
    let bits = |len: usize| (len as u64).checked_mul(8).map(u128::from).ok_or(OP);
    let lengths = (bits(aad.len())? << 64) | bits(data.len())?;
    Ok(ghash_mul(acc ^ lengths, h))
}
fn ctr(engine: &SubtleEngine, aes: &Aes, mut counter: u128, length: u8, data: &mut [u8]) -> Result<()> {
    if !(1..=128).contains(&length) {
        return Err(OP);
    }
    let mask = u128::MAX >> (128 - length);
    if data.len().div_ceil(16).saturating_sub(1) as u128 > mask {
        return Err(OP);
    }
    for chunk in data.chunks_mut(STREAM_CHUNK) {
        engine.check_active()?;
        for block in chunk.chunks_mut(16) {
            let stream = aes.encrypt_block(&counter.to_be_bytes());
            for (byte, k) in block.iter_mut().zip(stream) {
                *byte ^= k
            }
            counter = (counter & !mask) | (counter.wrapping_add(1) & mask);
        }
    }
    Ok(())
}
fn gcm(
    engine: &SubtleEngine, aes: &Aes, iv: &[u8], aad: &[u8], tag: u8, mut data: Vec<u8>, seal: bool,
) -> Result<Vec<u8>> {
    if iv.is_empty() || !matches!(tag, 32 | 64 | 96 | 104 | 112 | 120 | 128) {
        return Err(OP);
    }
    let n = usize::from(tag / 8);
    let len = if seal { data.len() } else { data.len().checked_sub(n).ok_or(OP)? };
    // SP 800-38D 5.2.1.1 reserves two counter values.
    if len.div_ceil(16) > u32::MAX as usize - 1 {
        return Err(OP);
    }
    let h = u128::from_be_bytes(aes.encrypt_block(&[0; 16]));
    let j = if iv.len() == 12 {
        let mut block = [0; 16];
        block[..12].copy_from_slice(iv);
        block[15] = 1;
        u128::from_be_bytes(block)
    } else {
        ghash(engine, h, &[], iv)?
    };
    let start = (j & !0xffff_ffff) | (j.wrapping_add(1) & 0xffff_ffff);
    let mask = u128::from_be_bytes(aes.encrypt_block(&j.to_be_bytes()));
    if seal {
        data.try_reserve_exact(n).map_err(|_| OP)?;
        ctr(engine, aes, start, 32, &mut data)?;
    }
    let auth = (mask ^ ghash(engine, h, aad, &data[..len])?).to_be_bytes();
    if seal {
        data.extend_from_slice(&auth[..n]);
    } else {
        // Authenticate the complete ciphertext before writing any plaintext.
        if !ct_eq(&data[len..], &auth[..n]) {
            return Err(OP);
        }
        data.truncate(len);
        ctr(engine, aes, start, 32, &mut data)?;
    }
    Ok(data)
}
fn cbc(engine: &SubtleEngine, aes: &Aes, iv: &[u8], mut out: Vec<u8>, encrypt: bool) -> Result<Vec<u8>> {
    let mut last: [u8; 16] = iv.try_into().map_err(|_| OP)?;
    if encrypt {
        let pad = 16 - out.len() % 16;
        out.try_reserve_exact(pad).map_err(|_| OP)?;
        out.resize(out.len() + pad, pad as u8);
    } else if out.is_empty() || out.len() % 16 != 0 {
        return Err(OP);
    }
    for chunk in out.chunks_mut(STREAM_CHUNK) {
        engine.check_active()?;
        for block in chunk.as_chunks_mut::<16>().0 {
            if encrypt {
                for (p, prev) in block.iter_mut().zip(last) {
                    *p ^= prev
                }
                *block = aes.encrypt_block(block);
                last = *block;
            } else {
                let ct = *block;
                *block = aes.decrypt_block(block);
                for (p, prev) in block.iter_mut().zip(last) {
                    *p ^= prev
                }
                last = ct;
            }
        }
    }
    if !encrypt {
        let pad = out[out.len() - 1];
        let mut bad = (pad == 0) as u8 | (pad > 16) as u8;
        for (i, &byte) in out.iter().rev().take(16).enumerate() {
            bad |= (byte ^ pad) & 0u8.wrapping_sub((i < usize::from(pad)) as u8);
        }
        if bad != 0 {
            return Err(OP);
        }
        out.truncate(out.len() - usize::from(pad));
    }
    Ok(out)
}
fn kw(aes: &Aes, data: &[u8], wrap: bool) -> Result<Vec<u8>> {
    if data.len() % 8 != 0 || data.len() < if wrap { 16 } else { 24 } {
        return Err(OP);
    }
    let mut a = [0xa6; 8];
    let mut r = if wrap {
        data.to_vec()
    } else {
        a.copy_from_slice(&data[..8]);
        data[8..].to_vec()
    };
    let n = r.len() / 8;
    for step in 0..6 * n {
        let t = if wrap { step + 1 } else { 6 * n - step };
        let off = (t - 1) % n * 8;
        let mut block = [0; 16];
        if !wrap {
            a = (u64::from_be_bytes(a) ^ t as u64).to_be_bytes()
        }
        block[..8].copy_from_slice(&a);
        block[8..].copy_from_slice(&r[off..off + 8]);
        block = if wrap { aes.encrypt_block(&block) } else { aes.decrypt_block(&block) };
        a.copy_from_slice(&block[..8]);
        r[off..off + 8].copy_from_slice(&block[8..]);
        if wrap {
            a = (u64::from_be_bytes(a) ^ t as u64).to_be_bytes()
        }
    }
    if wrap {
        Ok([&a[..], &r].concat())
    } else if ct_eq(&a, &[0xa6; 8]) {
        Ok(r)
    } else {
        Err(OP)
    }
}
pub enum EncryptParams {
    Gcm { iv: Vec<u8>, aad: Vec<u8>, tag_bits: u8 },
    Cbc { iv: Vec<u8> },
    Ctr { counter: Vec<u8>, length: u8 },
    Kw,
    Oaep { label: Vec<u8> },
    Ocb { iv: Vec<u8>, aad: Vec<u8>, tag_bits: u8 },
    ChaCha { iv: Vec<u8>, aad: Vec<u8> },
}
pub fn encrypt(k: &StoredCryptoKey, p: &EncryptParams, data: &[u8], rng: RngFn) -> Result<Vec<u8>> {
    SubtleEngine::default().crypt(k, p, Cow::Borrowed(data), rng, true, false)
}
pub fn decrypt(k: &StoredCryptoKey, p: &EncryptParams, data: &[u8], rng: RngFn) -> Result<Vec<u8>> {
    SubtleEngine::default().crypt(k, p, Cow::Borrowed(data), rng, false, false)
}
/// Separate entry points preserve wrapping-only key permissions.
pub fn wrap_bytes(k: &StoredCryptoKey, p: &EncryptParams, exported: &[u8], rng: RngFn) -> Result<Vec<u8>> {
    SubtleEngine::default().crypt(k, p, Cow::Borrowed(exported), rng, true, true)
}
pub fn unwrap_bytes(k: &StoredCryptoKey, p: &EncryptParams, data: &[u8], rng: RngFn) -> Result<Vec<u8>> {
    SubtleEngine::default().crypt(k, p, Cow::Borrowed(data), rng, false, true)
}
impl SubtleEngine {
    /// Reuse the Web IDL snapshot for the result. CBC and GCM need at most one extra block.
    pub fn encrypt_owned(&self, k: &StoredCryptoKey, p: &EncryptParams, data: Vec<u8>, rng: RngFn) -> Result<Vec<u8>> {
        self.crypt(k, p, Cow::Owned(data), rng, true, false)
    }
    pub fn decrypt_owned(&self, k: &StoredCryptoKey, p: &EncryptParams, data: Vec<u8>, rng: RngFn) -> Result<Vec<u8>> {
        self.crypt(k, p, Cow::Owned(data), rng, false, false)
    }
    fn crypt(
        &self, k: &StoredCryptoKey, p: &EncryptParams, data: Cow<'_, [u8]>, rng: RngFn, encrypt: bool, wrap: bool,
    ) -> Result<Vec<u8>> {
        k.check(match (encrypt, wrap) {
            (true, false) => KeyUsages::ENCRYPT,
            (false, false) => KeyUsages::DECRYPT,
            (true, true) => KeyUsages::WRAP_KEY,
            (false, true) => KeyUsages::UNWRAP_KEY,
        })?;
        self.check_active()?;
        match (&k.algorithm, p) {
            (KeyAlgorithm::Aes { mode, .. }, _) => {
                let aes = Aes::new(k.secret()?)?;
                match (mode, p) {
                    (AesMode::Gcm, EncryptParams::Gcm { iv, aad, tag_bits }) => {
                        gcm(self, &aes, iv, aad, *tag_bits, data.into_owned(), encrypt)
                    }
                    (AesMode::Ctr, EncryptParams::Ctr { counter, length }) => {
                        let counter = u128::from_be_bytes(counter.as_slice().try_into().map_err(|_| OP)?);
                        let mut out = data.into_owned();
                        ctr(self, &aes, counter, *length, &mut out)?;
                        Ok(out)
                    }
                    (AesMode::Cbc, EncryptParams::Cbc { iv }) => cbc(self, &aes, iv, data.into_owned(), encrypt),
                    (AesMode::Kw, EncryptParams::Kw) if wrap => kw(&aes, &data, encrypt),
                    (AesMode::Ocb, EncryptParams::Ocb { iv, aad, tag_bits }) => {
                        aead::ocb(&aes, iv, aad, *tag_bits, &data, encrypt)
                    }
                    _ => Err(ACCESS),
                }
            }
            (KeyAlgorithm::ChaCha20Poly1305, EncryptParams::ChaCha { iv, aad }) => {
                aead::chacha(k.secret()?, iv, aad, &data, encrypt)
            }
            (KeyAlgorithm::Rsa { kind: RsaAlgKind::Oaep, hash, .. }, EncryptParams::Oaep { label }) => {
                rsa::oaep(&k.material, *hash, label, &data, rng, encrypt)
            }
            _ => Err(ACCESS),
        }
    }
}
