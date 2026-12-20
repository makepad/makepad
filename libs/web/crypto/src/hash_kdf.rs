use crate::{
    argon2, ec, import_key, keccak, okp, Argon2Params, CryptoError, EcAlgKind, HashAlg, ImportData, KeyAlgorithm,
    KeyFormat, KeyMaterial, KeyUsages, Result, StoredCryptoKey, SubtleEngine, ACCESS, MAX_BYTES, OP,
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
fn sha1_compress(state: &mut [u32; 5], block: &[u8; 64]) {
    let mut words = [0; 80];
    for (i, w) in block.chunks_exact(4).enumerate() {
        words[i] = u32::from_be_bytes(w.try_into().unwrap());
    }
    for i in 16..80 {
        words[i] = (words[i - 3] ^ words[i - 8] ^ words[i - 14] ^ words[i - 16]).rotate_left(1);
    }
    let [mut a, mut b, mut c, mut d, mut e] = *state;
    // Keep round selection out of the inner loop of PBKDF2-HMAC-SHA1.
    macro_rules! rounds {
        ($range:expr, $f:expr, $k:expr) => {
            for &w in &words[$range] {
                let t = a.rotate_left(5).wrapping_add($f).wrapping_add(e).wrapping_add($k).wrapping_add(w);
                (a, b, c, d, e) = (t, a, b.rotate_left(30), c, d);
            }
        };
    }
    rounds!(0..20, (b & c) | (!b & d), 0x5a827999);
    rounds!(20..40, b ^ c ^ d, 0x6ed9eba1);
    rounds!(40..60, (b & c) | (b & d) | (c & d), 0x8f1bbcdc);
    rounds!(60..80, b ^ c ^ d, 0xca62c1d6);
    for (s, w) in state.iter_mut().zip([a, b, c, d, e]) {
        *s = s.wrapping_add(w)
    }
}
const SHA1_INIT: [u32; 5] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
fn sha1<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> Vec<u8> {
    let mut state = SHA1_INIT;
    let mut buf = [0; 64];
    let mut used = 0;
    let mut len = 0u64;
    for part in parts {
        len = len.wrapping_add(part.len() as u64);
        let mut rest = part;
        while !rest.is_empty() {
            let n = (64 - used).min(rest.len());
            buf[used..used + n].copy_from_slice(&rest[..n]);
            rest = &rest[n..];
            used += n;
            if used == 64 {
                sha1_compress(&mut state, &buf);
                used = 0
            }
        }
    }
    buf[used] = 0x80;
    buf[used + 1..].fill(0);
    if used >= 56 {
        sha1_compress(&mut state, &buf);
        buf.fill(0);
    }
    buf[56..].copy_from_slice(&len.wrapping_mul(8).to_be_bytes());
    sha1_compress(&mut state, &buf);
    state.into_iter().flat_map(u32::to_be_bytes).collect()
}
/// Incremental SHA. Buffers only the unfinished compression block.
pub fn digest_chunks<'a>(alg: HashAlg, chunks: impl IntoIterator<Item = &'a [u8]>) -> Vec<u8> {
    macro_rules! hash {
        ($state:ty) => {{
            let mut state = <$state>::new();
            for chunk in chunks {
                state.update(chunk);
            }
            state.finish().to_vec()
        }};
    }
    match alg {
        HashAlg::Sha1 => sha1(chunks),
        HashAlg::Sha256 => hash!(crypto::Sha256),
        HashAlg::Sha384 => hash!(hash_ext::Sha384),
        HashAlg::Sha512 => hash!(hash_ext::Sha512),
    }
}
pub fn digest(alg: HashAlg, data: &[u8]) -> Vec<u8> {
    digest_chunks(alg, data.chunks(crate::STREAM_CHUNK))
}
/// Every `digest` algorithm. Output lengths are in bits.
pub enum DigestAlg {
    Sha(HashAlg),
    /// 256, 384 or 512.
    Sha3(u16),
    CShake { strength: u16, length_bits: usize, function_name: Vec<u8>, customization: Vec<u8> },
    TurboShake { strength: u16, length_bits: usize, domain: u8 },
    Kangaroo { strength: u16, length_bits: usize, customization: Vec<u8> },
}
pub fn digest_with(alg: &DigestAlg, data: &[u8]) -> Result<Vec<u8>> {
    let bytes = |bits: usize| {
        let n = bits.div_ceil(8);
        (n <= MAX_BYTES).then_some(n).ok_or(OP)
    };
    let (mut out, bits) = match alg {
        DigestAlg::Sha(hash) => return Ok(digest(*hash, data)),
        DigestAlg::Sha3(256) => return Ok(keccak::sha3::<32>(&[data]).to_vec()),
        DigestAlg::Sha3(384) => return Ok(keccak::sha3::<48>(&[data]).to_vec()),
        DigestAlg::Sha3(_) => return Ok(keccak::sha3::<64>(&[data]).to_vec()),
        DigestAlg::CShake { strength, length_bits, function_name, customization } => {
            let mut s = keccak::Sponge::cshake((*strength).into(), function_name, customization);
            s.absorb(data);
            (s.squeeze(bytes(*length_bits)?), *length_bits)
        }
        DigestAlg::TurboShake { strength, length_bits, domain } => {
            if !(1..=0x7f).contains(domain) {
                return Err(CryptoError::OperationError("Invalid domain separation byte"));
            }
            let mut s = keccak::Sponge::turbo((*strength).into(), *domain);
            s.absorb(data);
            (s.squeeze(bytes(*length_bits)?), *length_bits)
        }
        DigestAlg::Kangaroo { strength, length_bits, customization } => (
            keccak::kangaroo((*strength).into(), data, customization, bytes(*length_bits)?),
            *length_bits,
        ),
    };
    if bits % 8 != 0 {
        *out.last_mut().unwrap() &= 0xff << (8 - bits % 8);
    }
    Ok(out)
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
                hashed = sha1([key]);
                &hashed[..]
            } else {
                key
            };
            for (p, k) in pad.iter_mut().zip(key) {
                *p ^= k
            }
            let mut inner = vec![&pad[..]];
            inner.extend_from_slice(parts);
            let hash = sha1(inner);
            for p in &mut pad {
                *p ^= 0x36 ^ 0x5c
            }
            let result = sha1([&pad[..], &hash]);
            wipe_bytes(&mut pad);
            result
        }
    }
}
/// HMAC with the key block already hashed, so a short message costs two compressions.
enum Keyed {
    Sha1([u32; 5], [u32; 5]),
    Sha256(crypto::Sha256, crypto::Sha256),
    Sha384(hash_ext::Sha384, hash_ext::Sha384),
    Sha512(hash_ext::Sha512, hash_ext::Sha512),
}
impl Keyed {
    /// `key` is at most one block.
    fn new(alg: HashAlg, key: &[u8]) -> Self {
        let mut inner = [0x36; 128];
        let mut outer = [0x5c; 128];
        for (i, k) in key.iter().enumerate() {
            inner[i] ^= k;
            outer[i] ^= k;
        }
        macro_rules! states {
            ($variant:ident, $hasher:ty) => {{
                let mut states = (<$hasher>::new(), <$hasher>::new());
                states.0.update(&inner[..alg.block_len()]);
                states.1.update(&outer[..alg.block_len()]);
                Self::$variant(states.0, states.1)
            }};
        }
        let keyed = match alg {
            HashAlg::Sha1 => {
                let mut states = (SHA1_INIT, SHA1_INIT);
                sha1_compress(&mut states.0, inner[..64].try_into().unwrap());
                sha1_compress(&mut states.1, outer[..64].try_into().unwrap());
                Self::Sha1(states.0, states.1)
            }
            HashAlg::Sha256 => states!(Sha256, crypto::Sha256),
            HashAlg::Sha384 => states!(Sha384, hash_ext::Sha384),
            HashAlg::Sha512 => states!(Sha512, hash_ext::Sha512),
        };
        wipe_bytes(&mut inner);
        wipe_bytes(&mut outer);
        keyed
    }
    /// Replaces `u`, one digest long, with its MAC.
    fn chain(&self, u: &mut [u8]) {
        macro_rules! mac {
            ($inner:expr, $outer:expr) => {{
                let mut inner = $inner.clone();
                inner.update(u);
                let mut outer = $outer.clone();
                outer.update(&inner.finish());
                u.copy_from_slice(&outer.finish());
            }};
        }
        match self {
            Self::Sha1(inner, outer) => {
                // One padded block after the key block: 20 bytes of message.
                let mut block = [0; 64];
                block[..20].copy_from_slice(u);
                block[20] = 0x80;
                block[56..].copy_from_slice(&(84u64 * 8).to_be_bytes());
                for start in [inner, outer] {
                    let mut state = *start;
                    sha1_compress(&mut state, &block);
                    for (out, word) in block[..20].chunks_exact_mut(4).zip(state) {
                        out.copy_from_slice(&word.to_be_bytes());
                    }
                }
                u.copy_from_slice(&block[..20]);
            }
            Self::Sha256(inner, outer) => mac!(inner, outer),
            Self::Sha384(inner, outer) => mac!(inner, outer),
            Self::Sha512(inner, outer) => mac!(inner, outer),
        }
    }
}
pub fn hkdf(alg: HashAlg, ikm: &[u8], salt: &[u8], info: &[u8], len: usize) -> Result<Vec<u8>> {
    if len > 255 * alg.bytes() {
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
        if !(1..=10_000_000).contains(&iterations) || len > MAX_BYTES {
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
        let keyed = Keyed::new(alg, password);
        for i in 1..=len.div_ceil(alg.bytes()) {
            self.check_active()?;
            let mut u = hmac(alg, password, &[salt, &(i as u32).to_be_bytes()]);
            let mut block = u.clone();
            for _ in 1..iterations {
                self.check_active()?;
                keyed.chain(&mut u);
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
    Argon2 { variant: crate::Argon2Variant, params: Argon2Params },
    Ecdh(&'a StoredCryptoKey),
    /// X25519 or X448, by the peer's curve.
    Okp(&'a StoredCryptoKey),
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
        if alg.is_asymmetric() {
            return Err(CryptoError::NotSupported("Cannot derive an asymmetric key"));
        }
        let bits = if alg.is_kdf() { None } else { Some(alg.secret_bits()?) };
        let raw = self.derive(base, p, bits)?;
        import_key(KeyFormat::RawSecret, &ImportData::Bytes(raw), alg, extractable, usages)
    }
    fn derive(&self, base: &StoredCryptoKey, p: &DeriveParams, bits: Option<usize>) -> Result<Vec<u8>> {
        let bytes = || bits.filter(|b| *b % 8 == 0 && b / 8 <= MAX_BYTES).map(|b| b / 8).ok_or(OP);
        // A key agreement gives a prefix of its shared secret.
        let prefix = |mut secret: Vec<u8>| {
            let bits = bits.unwrap_or(secret.len() * 8);
            if bits > secret.len() * 8 {
                return Err(OP);
            }
            secret.truncate(bits.div_ceil(8));
            if bits % 8 != 0 {
                *secret.last_mut().unwrap() &= 0xff << (8 - bits % 8);
            }
            Ok(secret)
        };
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
                prefix(ec::agree(*curve, d.as_bytes(), point_uncompressed)?)
            }
            (KeyAlgorithm::Argon2 { variant }, DeriveParams::Argon2 { variant: wanted, params }) if variant == wanted => {
                let length = bytes()?;
                params.check(length)?;
                argon2::derive(self, *variant, base.secret()?, params, length)
            }
            (KeyAlgorithm::Okp { curve }, DeriveParams::Okp(peer))
                if peer.algorithm == base.algorithm && !curve.signs() =>
            {
                let (KeyMaterial::OkpPrivate { d, .. }, KeyMaterial::OkpPublic { x, .. }) =
                    (&base.material, &peer.material)
                else {
                    return Err(ACCESS);
                };
                prefix(okp::shared(*curve, d.as_bytes(), x)?)
            }
            _ => Err(ACCESS),
        }
    }
}
