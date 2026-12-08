use crate::{
    ec, import_key, CryptoError, EcAlgKind, HashAlg, ImportData, KeyAlgorithm, KeyFormat, KeyMaterial, KeyUsages,
    Result, StoredCryptoKey, SubtleEngine, ACCESS, MAX_BYTES, OP,
};
use makepad_os_net::{crypto, hash_ext};
use std::sync::atomic::{compiler_fence, AtomicU8, Ordering};

pub(crate) use crypto::constant_time_eq as ct_eq;
pub(crate) fn wipe_bytes(bytes: &mut [u8]) {
    for b in bytes {
        AtomicU8::from_mut(b).store(0, Ordering::Release);
    }
    compiler_fence(Ordering::SeqCst);
}

impl HashAlg {
    pub fn bytes(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }
    pub(crate) fn block_len(self) -> usize {
        match self {
            Self::Sha1 | Self::Sha256 => 64,
            _ => 128,
        }
    }
}
fn sha1(parts: &[&[u8]]) -> Vec<u8> {
    fn compress(state: &mut [u32; 5], block: &[u8; 64]) {
        let mut words = [0; 80];
        for (i, w) in block.chunks_exact(4).enumerate() {
            words[i] = u32::from_be_bytes(w.try_into().unwrap());
        }
        for i in 16..80 {
            words[i] = (words[i - 3] ^ words[i - 8] ^ words[i - 14] ^ words[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = *state;
        for (i, w) in words.into_iter().enumerate() {
            let (f, k) = match i {
                0..20 => ((b & c) | (!b & d), 0x5a827999),
                20..40 => (b ^ c ^ d, 0x6ed9eba1),
                40..60 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(w);
            (a, b, c, d, e) = (t, a, b.rotate_left(30), c, d);
        }
        for (s, w) in state.iter_mut().zip([a, b, c, d, e]) {
            *s = s.wrapping_add(w)
        }
    }
    let mut state = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
    let mut buf = [0; 64];
    let mut used = 0;
    let mut len = 0u64;
    for &part in parts {
        len = len.wrapping_add(part.len() as u64);
        let mut rest = part;
        while !rest.is_empty() {
            let n = (64 - used).min(rest.len());
            buf[used..used + n].copy_from_slice(&rest[..n]);
            rest = &rest[n..];
            used += n;
            if used == 64 {
                compress(&mut state, &buf);
                used = 0
            }
        }
    }
    buf[used] = 0x80;
    buf[used + 1..].fill(0);
    if used >= 56 {
        compress(&mut state, &buf);
        buf.fill(0);
    }
    buf[56..].copy_from_slice(&len.wrapping_mul(8).to_be_bytes());
    compress(&mut state, &buf);
    state.into_iter().flat_map(u32::to_be_bytes).collect()
}
pub fn digest(alg: HashAlg, data: &[u8]) -> Vec<u8> {
    match alg {
        HashAlg::Sha1 => sha1(&[data]),
        HashAlg::Sha256 => crypto::sha256(data).to_vec(),
        HashAlg::Sha384 => hash_ext::sha384(data).to_vec(),
        HashAlg::Sha512 => hash_ext::sha512(data).to_vec(),
    }
}
pub fn hmac(alg: HashAlg, key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    match alg {
        HashAlg::Sha256 => crypto::hmac_sha256(key, parts).to_vec(),
        HashAlg::Sha384 => hash_ext::hmac_sha384(key, parts).to_vec(),
        HashAlg::Sha512 => hash_ext::hmac_sha512(key, parts).to_vec(),
        HashAlg::Sha1 => {
            let mut pad = [0x36; 64];
            let hashed;
            let key = if key.len() > 64 {
                hashed = sha1(&[key]);
                &hashed[..]
            } else {
                key
            };
            for (p, k) in pad.iter_mut().zip(key) {
                *p ^= k
            }
            let mut inner = vec![&pad[..]];
            inner.extend_from_slice(parts);
            let hash = sha1(&inner);
            for p in &mut pad {
                *p ^= 0x36 ^ 0x5c
            }
            let result = sha1(&[&pad, &hash]);
            wipe_bytes(&mut pad);
            result
        }
    }
}
pub fn hkdf(alg: HashAlg, ikm: &[u8], salt: &[u8], info: &[u8], len: usize) -> Result<Vec<u8>> {
    if len == 0 || len > 255 * alg.bytes() {
        return Err(OP);
    }
    let mut prk = hmac(alg, salt, &[ikm]);
    let mut t = Vec::new();
    let mut out = Vec::with_capacity(len);
    for counter in 1..=len.div_ceil(alg.bytes()) {
        t = hmac(alg, &prk, &[&t, info, &[counter as u8]]);
        out.extend_from_slice(&t[..(len - out.len()).min(t.len())]);
    }
    wipe_bytes(&mut prk);
    wipe_bytes(&mut t);
    Ok(out)
}
pub fn pbkdf2(alg: HashAlg, password: &[u8], salt: &[u8], iterations: u32, len: usize) -> Result<Vec<u8>> {
    SubtleEngine::default().pbkdf2(alg, password, salt, iterations, len)
}
impl SubtleEngine {
    fn pbkdf2(&self, alg: HashAlg, password: &[u8], salt: &[u8], iterations: u32, len: usize) -> Result<Vec<u8>> {
        if !(1..=10_000_000).contains(&iterations) || len == 0 || len > MAX_BYTES {
            return Err(CryptoError::OperationError("Invalid PBKDF2 parameters"));
        }
        let mut out = Vec::with_capacity(len);
        // HMAC reduces a long password only once for this derivation.
        let reduced;
        let password = if password.len() > alg.block_len() {
            reduced = crate::SecretBytes(digest(alg, password));
            reduced.as_bytes()
        } else {
            password
        };
        for i in 1..=len.div_ceil(alg.bytes()) {
            self.check_active()?;
            let mut u = hmac(alg, password, &[salt, &(i as u32).to_be_bytes()]);
            let mut block = u.clone();
            for _ in 1..iterations {
                self.check_active()?;
                u = hmac(alg, password, &[&u]);
                for (a, b) in block.iter_mut().zip(&u) {
                    *a ^= b
                }
            }
            out.extend_from_slice(&block[..(len - out.len()).min(block.len())]);
            wipe_bytes(&mut u);
            wipe_bytes(&mut block);
        }
        Ok(out)
    }
}
pub enum DeriveParams<'a> {
    Hkdf { hash: HashAlg, salt: Vec<u8>, info: Vec<u8> },
    Pbkdf2 { hash: HashAlg, salt: Vec<u8>, iterations: u32 },
    Ecdh(&'a StoredCryptoKey),
}
pub fn derive_bits(base: &StoredCryptoKey, p: &DeriveParams, length_bits: Option<usize>) -> Result<Vec<u8>> {
    SubtleEngine::default().derive_bits(base, p, length_bits)
}
pub fn derive_key(
    base: &StoredCryptoKey,
    p: &DeriveParams,
    alg: &KeyAlgorithm,
    extractable: bool,
    usages: KeyUsages,
) -> Result<StoredCryptoKey> {
    SubtleEngine::default().derive_key(base, p, alg, extractable, usages)
}
impl SubtleEngine {
    pub fn derive_bits(&self, base: &StoredCryptoKey, p: &DeriveParams, length_bits: Option<usize>) -> Result<Vec<u8>> {
        base.check(KeyUsages::DERIVE_BITS)?;
        self.derive(base, p, length_bits)
    }
    pub fn derive_key(
        &self,
        base: &StoredCryptoKey,
        p: &DeriveParams,
        alg: &KeyAlgorithm,
        extractable: bool,
        usages: KeyUsages,
    ) -> Result<StoredCryptoKey> {
        base.check(KeyUsages::DERIVE_KEY)?;
        let bits = match alg {
            KeyAlgorithm::Hkdf | KeyAlgorithm::Pbkdf2 => None,
            KeyAlgorithm::Hmac { .. } | KeyAlgorithm::Aes { .. } => Some(alg.secret_bits()?),
            _ => return Err(CryptoError::NotSupported("Cannot derive an asymmetric key")),
        };
        let raw = self.derive(base, p, bits)?;
        import_key(KeyFormat::Raw, &ImportData::Bytes(raw), alg, extractable, usages)
    }
    fn derive(&self, base: &StoredCryptoKey, p: &DeriveParams, bits: Option<usize>) -> Result<Vec<u8>> {
        let bytes = || bits.filter(|b| *b > 0 && *b % 8 == 0 && b / 8 <= MAX_BYTES).map(|b| b / 8).ok_or(OP);
        match (&base.algorithm, p) {
            (KeyAlgorithm::Hkdf, DeriveParams::Hkdf { hash, salt, info }) => {
                hkdf(*hash, base.secret()?, salt, info, bytes()?)
            }
            (KeyAlgorithm::Pbkdf2, DeriveParams::Pbkdf2 { hash, salt, iterations }) => {
                self.pbkdf2(*hash, base.secret()?, salt, *iterations, bytes()?)
            }
            (KeyAlgorithm::Ec { kind: EcAlgKind::Ecdh, curve }, DeriveParams::Ecdh(peer))
                if peer.algorithm == base.algorithm =>
            {
                let (KeyMaterial::EcPrivate { d, .. }, KeyMaterial::EcPublic { point_uncompressed, .. }) =
                    (&base.material, &peer.material)
                else {
                    return Err(ACCESS);
                };
                let bits = bits.unwrap_or(curve.bytes() * 8);
                if bits > curve.bytes() * 8 {
                    return Err(OP);
                }
                let mut out = ec::agree(*curve, d.as_bytes(), point_uncompressed)?;
                out.truncate(bits.div_ceil(8));
                if bits % 8 != 0 {
                    *out.last_mut().unwrap() &= 0xff << (8 - bits % 8);
                }
                Ok(out)
            }
            _ => Err(ACCESS),
        }
    }
}
