#![forbid(unsafe_code)]
//! Web Cryptography operations. The caller supplies the platform entropy source.
mod aead;
mod aes;
mod argon2;
mod curve448;
mod ec;
mod formats;
mod hash_kdf;
mod keccak;
mod mldsa;
mod mlkem;
mod okp;
mod pq;
mod rsa;

pub use aes::{decrypt, encrypt, unwrap_bytes, wrap_bytes, AesMode, EncryptParams};
pub use argon2::{Argon2Params, Argon2Variant};
pub use ec::{EcAlgKind, NamedCurve};
pub use formats::{export_key, import_key, ExportData, ImportData, JsonWebKey, KeyFormat};
/// Whether an algorithm imports and exports a format.
pub fn supports_format(algorithm: &KeyAlgorithm, format: KeyFormat) -> bool {
    formats::registered(algorithm, format)
}
use hash_kdf::{ct_eq, wipe_bytes};
pub use hash_kdf::{derive_bits, derive_key, digest, digest_chunks, digest_with, hkdf, hmac, pbkdf2, DeriveParams, DigestAlg};
pub use okp::OkpCurve;
pub use pq::PqKind;
pub use rsa::{RsaAlgKind, MAX_RSA_BITS};
/// Whether RSA key generation accepts these parameters.
pub fn check_rsa_parameters(modulus_length: u16, public_exponent: &[u8]) -> Result<()> {
    rsa::check_parameters(modulus_length, public_exponent)
}
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
pub type RngFn = fn(&mut [u8]) -> std::io::Result<()>;
pub type Result<T> = std::result::Result<T, CryptoError>;
/// Aligned to SHA and AES blocks. A scheduling quantum, never an input limit.
const STREAM_CHUNK: usize = 64 << 10;
/// Resource bound for derived material, key imports and extensible output lengths.
pub const MAX_BYTES: usize = 64 << 20;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CryptoError {
    NotSupported(&'static str),
    InvalidAccess(&'static str),
    DataError(&'static str),
    OperationError(&'static str),
    SyntaxError(&'static str),
    TypeError(&'static str),
}
const ACCESS: CryptoError = CryptoError::InvalidAccess("Key does not permit this operation");
const DATA: CryptoError = CryptoError::DataError("Invalid key data");
const OP: CryptoError = CryptoError::OperationError("Cryptographic operation failed");
fn random(rng: RngFn, out: &mut [u8]) -> Result<()> {
    rng(out).map_err(|_| OP)
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashAlg {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyType {
    Public,
    Private,
    Secret,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyUsages(pub u16);
impl KeyUsages {
    pub const ENCRYPT: u16 = 1;
    pub const DECRYPT: u16 = 2;
    pub const SIGN: u16 = 4;
    pub const VERIFY: u16 = 8;
    pub const DERIVE_KEY: u16 = 16;
    pub const DERIVE_BITS: u16 = 32;
    pub const WRAP_KEY: u16 = 64;
    pub const UNWRAP_KEY: u16 = 128;
    pub const ENCAPSULATE_KEY: u16 = 256;
    pub const ENCAPSULATE_BITS: u16 = 512;
    pub const DECAPSULATE_KEY: u16 = 1024;
    pub const DECAPSULATE_BITS: u16 = 2048;
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyAlgorithm {
    Aes { mode: AesMode, length_bits: u16 },
    Hmac { hash: HashAlg, length_bits: usize },
    ChaCha20Poly1305,
    /// `strength` is 128 or 256.
    Kmac { strength: u16, length_bits: usize },
    Hkdf,
    Pbkdf2,
    Argon2 { variant: Argon2Variant },
    Ec { kind: EcAlgKind, curve: NamedCurve },
    Rsa { kind: RsaAlgKind, modulus_length: u16, public_exponent: Vec<u8>, hash: HashAlg },
    Okp { curve: OkpCurve },
    Pq { kind: PqKind },
}
pub type GenerateParams = KeyAlgorithm;
pub type ImportParams = KeyAlgorithm;
pub struct SecretBytes(Vec<u8>);
impl SecretBytes {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}
impl Drop for SecretBytes {
    fn drop(&mut self) {
        wipe_bytes(&mut self.0)
    }
}
pub enum KeyMaterial {
    Secret(SecretBytes),
    EcPublic {
        curve: NamedCurve,
        point_uncompressed: Vec<u8>,
    },
    EcPrivate {
        curve: NamedCurve,
        d: SecretBytes,
        pub_uncompressed: Vec<u8>,
    },
    RsaPublic {
        n: Vec<u8>,
        e: Vec<u8>,
    },
    RsaPrivate {
        n: Vec<u8>,
        e: Vec<u8>,
        d: SecretBytes,
        p: SecretBytes,
        q: SecretBytes,
        dp: SecretBytes,
        dq: SecretBytes,
        qi: SecretBytes,
    },
    OkpPublic {
        curve: OkpCurve,
        x: Vec<u8>,
    },
    OkpPrivate {
        curve: OkpCurve,
        d: SecretBytes,
        x: Vec<u8>,
    },
    PqPublic {
        public: Vec<u8>,
    },
    PqPrivate {
        seed: SecretBytes,
        public: Vec<u8>,
    },
}
pub struct StoredCryptoKey {
    pub key_type: KeyType,
    pub extractable: bool,
    pub algorithm: KeyAlgorithm,
    pub usages: KeyUsages,
    pub material: KeyMaterial,
}
pub enum GeneratedKey {
    Secret(StoredCryptoKey),
    Pair { public: StoredCryptoKey, private: StoredCryptoKey },
}
impl KeyAlgorithm {
    /// The name `CryptoKey.algorithm` reports.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Aes { mode, .. } => match mode {
                AesMode::Cbc => "AES-CBC",
                AesMode::Ctr => "AES-CTR",
                AesMode::Gcm => "AES-GCM",
                AesMode::Kw => "AES-KW",
                AesMode::Ocb => "AES-OCB",
            },
            Self::ChaCha20Poly1305 => "ChaCha20-Poly1305",
            Self::Hmac { .. } => "HMAC",
            Self::Kmac { strength: 128, .. } => "KMAC128",
            Self::Kmac { .. } => "KMAC256",
            Self::Hkdf => "HKDF",
            Self::Pbkdf2 => "PBKDF2",
            Self::Argon2 { variant } => variant.name(),
            Self::Ec { kind: EcAlgKind::Ecdsa, .. } => "ECDSA",
            Self::Ec { kind: EcAlgKind::Ecdh, .. } => "ECDH",
            Self::Rsa { kind: RsaAlgKind::Pss, .. } => "RSA-PSS",
            Self::Rsa { kind: RsaAlgKind::Oaep, .. } => "RSA-OAEP",
            Self::Rsa { kind: RsaAlgKind::Pkcs1, .. } => "RSASSA-PKCS1-v1_5",
            Self::Okp { curve } => curve.name(),
            Self::Pq { kind } => kind.name(),
        }
    }
    pub fn is_asymmetric(&self) -> bool {
        matches!(self, Self::Ec { .. } | Self::Rsa { .. } | Self::Okp { .. } | Self::Pq { .. })
    }
    /// Keys that only feed a derivation: never extractable, never generated.
    pub fn is_kdf(&self) -> bool {
        matches!(self, Self::Hkdf | Self::Pbkdf2 | Self::Argon2 { .. })
    }
    /// The usages a key of this algorithm and type may hold.
    pub fn allowed(&self, ty: KeyType) -> u16 {
        use KeyType::*;
        use KeyUsages as U;
        let cipher = U::ENCRYPT | U::DECRYPT | U::WRAP_KEY | U::UNWRAP_KEY;
        let derive = U::DERIVE_BITS | U::DERIVE_KEY;
        match self {
            Self::Aes { mode: AesMode::Kw, .. } if ty == Secret => U::WRAP_KEY | U::UNWRAP_KEY,
            Self::Aes { .. } | Self::ChaCha20Poly1305 if ty == Secret => cipher,
            Self::Hmac { .. } | Self::Kmac { .. } if ty == Secret => U::SIGN | U::VERIFY,
            Self::Hkdf | Self::Pbkdf2 | Self::Argon2 { .. } if ty == Secret => derive,
            Self::Ec { kind: EcAlgKind::Ecdh, .. } if ty == Private => derive,
            Self::Okp { curve } if !curve.signs() && ty == Private => derive,
            Self::Okp { curve } if curve.signs() => signature_usage(ty),
            Self::Ec { kind: EcAlgKind::Ecdsa, .. }
            | Self::Rsa { kind: RsaAlgKind::Pkcs1 | RsaAlgKind::Pss, .. } => signature_usage(ty),
            Self::Rsa { kind: RsaAlgKind::Oaep, .. } => match ty {
                Public => U::ENCRYPT | U::WRAP_KEY,
                Private => U::DECRYPT | U::UNWRAP_KEY,
                Secret => 0,
            },
            Self::Pq { kind } if kind.is_kem() => match ty {
                Public => U::ENCAPSULATE_KEY | U::ENCAPSULATE_BITS,
                Private => U::DECAPSULATE_KEY | U::DECAPSULATE_BITS,
                Secret => 0,
            },
            Self::Pq { .. } => signature_usage(ty),
            _ => 0,
        }
    }
    pub fn secret_bits(&self) -> Result<usize> {
        match *self {
            Self::Aes { length_bits: n @ (128 | 192 | 256), .. } => Ok(n as usize),
            Self::ChaCha20Poly1305 => Ok(256),
            Self::Hmac { length_bits: 0, hash } => Ok(hash.block_len() * 8),
            Self::Kmac { length_bits: 0, strength } => Ok(strength.into()),
            Self::Hmac { length_bits, .. } | Self::Kmac { length_bits, .. }
                if length_bits.div_ceil(8) <= MAX_BYTES =>
            {
                Ok(length_bits)
            }
            _ => Err(OP),
        }
    }
}
fn signature_usage(ty: KeyType) -> u16 {
    match ty {
        KeyType::Private => KeyUsages::SIGN,
        KeyType::Public => KeyUsages::VERIFY,
        KeyType::Secret => 0,
    }
}
impl StoredCryptoKey {
    fn check(&self, usage: u16) -> Result<()> {
        (self.usages.0 & usage != 0).then_some(()).ok_or(ACCESS)
    }
    fn secret(&self) -> Result<&[u8]> {
        match &self.material {
            KeyMaterial::Secret(s) => Ok(s.as_bytes()),
            _ => Err(ACCESS),
        }
    }
}
pub fn generate_key(params: &GenerateParams, extractable: bool, usages: KeyUsages, rng: RngFn) -> Result<GeneratedKey> {
    SubtleEngine::default().generate_key(params, extractable, usages, rng)
}
/// A document can cancel long-running work on navigation without waiting for a worker.
#[derive(Clone, Default)]
pub struct SubtleEngine {
    cancelled: Arc<AtomicBool>,
}
impl SubtleEngine {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed)
    }
    fn check_active(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Relaxed) {
            Err(CryptoError::OperationError("Document closed"))
        } else {
            Ok(())
        }
    }
    pub fn generate_key(
        &self,
        params: &GenerateParams,
        extractable: bool,
        usages: KeyUsages,
        rng: RngFn,
    ) -> Result<GeneratedKey> {
        self.check_active()?;
        // The order is observable: usages outside the algorithm's set (SyntaxError), then the
        // key parameters (OperationError), then a secret or private key with no usage.
        let bad = CryptoError::SyntaxError("Invalid key usages");
        if params.is_asymmetric() {
            let public = params.allowed(KeyType::Public);
            let private = params.allowed(KeyType::Private);
            if usages.0 & !(public | private) != 0 {
                return Err(bad);
            }
            if let KeyAlgorithm::Rsa { modulus_length, public_exponent, .. } = params {
                rsa::check_parameters(*modulus_length, public_exponent)?;
            }
            if usages.0 & private == 0 {
                return Err(bad);
            }
            let (public_material, private_material) = match params {
                KeyAlgorithm::Ec { curve, .. } => ec::generate(*curve, rng)?,
                KeyAlgorithm::Rsa { modulus_length, public_exponent, .. } => {
                    rsa::generate(*modulus_length, public_exponent, rng, self)?
                }
                KeyAlgorithm::Okp { curve } => okp::generate(*curve, rng)?,
                KeyAlgorithm::Pq { kind } => {
                    let (seed, public) = pq::generate(*kind, rng)?;
                    (KeyMaterial::PqPublic { public: public.clone() }, KeyMaterial::PqPrivate { seed, public })
                }
                _ => return Err(OP),
            };
            let mut algorithm = params.clone();
            if let (KeyAlgorithm::Rsa { public_exponent, .. }, KeyMaterial::RsaPublic { e, .. }) =
                (&mut algorithm, &public_material)
            {
                public_exponent.clone_from(e);
            }
            let build = |material, key_type, extractable, mask| StoredCryptoKey {
                material,
                key_type,
                extractable,
                algorithm: algorithm.clone(),
                usages: KeyUsages(usages.0 & mask),
            };
            return Ok(GeneratedKey::Pair {
                public: build(public_material, KeyType::Public, true, public),
                private: build(private_material, KeyType::Private, extractable, private),
            });
        }
        if usages.0 & !params.allowed(KeyType::Secret) != 0 {
            return Err(bad);
        }
        let bits = params.secret_bits()?;
        if usages.0 == 0 {
            return Err(bad);
        }
        let mut secret = SecretBytes(vec![0; bits.div_ceil(8)]);
        random(rng, &mut secret.0)?;
        if bits % 8 != 0 {
            *secret.0.last_mut().unwrap() &= 0xff << (8 - bits % 8);
        }
        let mut algorithm = params.clone();
        if let KeyAlgorithm::Hmac { length_bits, .. } | KeyAlgorithm::Kmac { length_bits, .. } = &mut algorithm {
            *length_bits = bits;
        }
        Ok(GeneratedKey::Secret(StoredCryptoKey {
            material: KeyMaterial::Secret(secret),
            key_type: KeyType::Secret,
            extractable,
            usages,
            algorithm,
        }))
    }
}
pub enum SignParams {
    Hmac,
    Kmac { strength: u16, length_bits: usize, customization: Vec<u8> },
    Ecdsa(HashAlg),
    EdDsa(OkpCurve),
    Pkcs1,
    Pss { salt_length: usize },
    MlDsa { kind: PqKind, context: Vec<u8> },
}
/// KMAC over `data`; a length that is not whole bytes keeps the leading bits.
fn kmac(k: &StoredCryptoKey, strength: u16, bits: usize, customization: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    if bits.div_ceil(8) > MAX_BYTES {
        return Err(OP);
    }
    let mut out = keccak::kmac(strength.into(), k.secret()?, customization, data, bits.div_ceil(8));
    if bits % 8 != 0 {
        *out.last_mut().unwrap() &= 0xff << (8 - bits % 8);
    }
    Ok(out)
}
pub fn sign(k: &StoredCryptoKey, p: &SignParams, data: &[u8], rng: RngFn) -> Result<Vec<u8>> {
    k.check(KeyUsages::SIGN)?;
    match (&k.algorithm, p, &k.material) {
        (KeyAlgorithm::Hmac { hash, .. }, SignParams::Hmac, _) => Ok(hmac(*hash, k.secret()?, &[data])),
        (KeyAlgorithm::Kmac { strength, .. }, SignParams::Kmac { strength: wanted, length_bits, customization }, _)
            if strength == wanted =>
        {
            kmac(k, *strength, *length_bits, customization, data)
        }
        (
            KeyAlgorithm::Ec { kind: EcAlgKind::Ecdsa, curve },
            SignParams::Ecdsa(hash),
            KeyMaterial::EcPrivate { d, .. },
        ) => ec::sign(*curve, *hash, d.as_bytes(), data),
        (KeyAlgorithm::Okp { curve }, SignParams::EdDsa(wanted), KeyMaterial::OkpPrivate { d, .. })
            if curve == wanted =>
        {
            okp::sign(*curve, d.as_bytes(), data)
        }
        (KeyAlgorithm::Pq { kind }, SignParams::MlDsa { kind: wanted, context }, KeyMaterial::PqPrivate { seed, .. })
            if kind == wanted =>
        {
            pq::sign(*kind, seed.as_bytes(), data, context, rng)
        }
        (KeyAlgorithm::Rsa { kind, hash, .. }, SignParams::Pkcs1 | SignParams::Pss { .. }, _) => {
            rsa::sign(&k.material, *kind, *hash, p, data, rng)
        }
        _ => Err(ACCESS),
    }
}
pub fn verify(k: &StoredCryptoKey, p: &SignParams, sig: &[u8], data: &[u8]) -> Result<bool> {
    k.check(KeyUsages::VERIFY)?;
    match (&k.algorithm, p, &k.material) {
        (KeyAlgorithm::Hmac { hash, .. }, SignParams::Hmac, _) => Ok(ct_eq(&hmac(*hash, k.secret()?, &[data]), sig)),
        (KeyAlgorithm::Kmac { strength, .. }, SignParams::Kmac { strength: wanted, length_bits, customization }, _)
            if strength == wanted =>
        {
            Ok(ct_eq(&kmac(k, *strength, *length_bits, customization, data)?, sig))
        }
        (
            KeyAlgorithm::Ec { kind: EcAlgKind::Ecdsa, curve },
            SignParams::Ecdsa(hash),
            KeyMaterial::EcPublic { point_uncompressed, .. },
        ) => Ok(ec::verify(*curve, *hash, point_uncompressed, sig, data)),
        (KeyAlgorithm::Okp { curve }, SignParams::EdDsa(wanted), KeyMaterial::OkpPublic { x, .. }) if curve == wanted => {
            okp::verify(*curve, x, data, sig)
        }
        (KeyAlgorithm::Pq { kind }, SignParams::MlDsa { kind: wanted, context }, KeyMaterial::PqPublic { public })
            if kind == wanted =>
        {
            pq::verify(*kind, public, data, context, sig)
        }
        (KeyAlgorithm::Rsa { kind, hash, .. }, SignParams::Pkcs1 | SignParams::Pss { .. }, _) => {
            rsa::verify(&k.material, *kind, *hash, p, sig, data)
        }
        _ => Err(ACCESS),
    }
}
/// The shared secret and ciphertext for a KEM public key; `usage` is the operation asked for.
pub fn encapsulate(k: &StoredCryptoKey, usage: u16, rng: RngFn) -> Result<(Vec<u8>, Vec<u8>)> {
    k.check(usage)?;
    match (&k.algorithm, &k.material) {
        (KeyAlgorithm::Pq { kind }, KeyMaterial::PqPublic { public }) => pq::encapsulate(*kind, public, rng),
        _ => Err(ACCESS),
    }
}
pub fn decapsulate(k: &StoredCryptoKey, usage: u16, ciphertext: &[u8]) -> Result<Vec<u8>> {
    k.check(usage)?;
    match (&k.algorithm, &k.material) {
        (KeyAlgorithm::Pq { kind }, KeyMaterial::PqPrivate { seed, .. }) => {
            pq::decapsulate(*kind, seed.as_bytes(), ciphertext)
        }
        _ => Err(ACCESS),
    }
}
/// The public key of a private key, always extractable.
pub fn get_public_key(k: &StoredCryptoKey, usages: KeyUsages) -> Result<StoredCryptoKey> {
    if !k.algorithm.is_asymmetric() {
        return Err(CryptoError::NotSupported("The key has no public key"));
    }
    if k.key_type != KeyType::Private {
        return Err(ACCESS);
    }
    if usages.0 & !k.algorithm.allowed(KeyType::Public) != 0 {
        return Err(CryptoError::SyntaxError("Invalid key usages"));
    }
    let material = match &k.material {
        KeyMaterial::EcPrivate { curve, pub_uncompressed, .. } => {
            KeyMaterial::EcPublic { curve: *curve, point_uncompressed: pub_uncompressed.clone() }
        }
        KeyMaterial::RsaPrivate { n, e, .. } => KeyMaterial::RsaPublic { n: n.clone(), e: e.clone() },
        KeyMaterial::OkpPrivate { curve, x, .. } => KeyMaterial::OkpPublic { curve: *curve, x: x.clone() },
        KeyMaterial::PqPrivate { public, .. } => KeyMaterial::PqPublic { public: public.clone() },
        _ => return Err(ACCESS),
    };
    Ok(StoredCryptoKey {
        key_type: KeyType::Public,
        extractable: true,
        algorithm: k.algorithm.clone(),
        usages,
        material,
    })
}
