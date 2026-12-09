#![forbid(unsafe_code)]
//! Web Cryptography operations. The caller supplies the platform entropy source.
mod aes;
mod ec;
mod formats;
mod hash_kdf;
mod rsa;

pub use aes::{decrypt, encrypt, unwrap_bytes, wrap_bytes, AesMode, EncryptParams};
pub use ec::{EcAlgKind, NamedCurve};
pub use formats::{export_key, import_key, ExportData, ImportData, JsonWebKey, KeyFormat};
use hash_kdf::{ct_eq, wipe_bytes};
pub use hash_kdf::{derive_bits, derive_key, digest, hkdf, hmac, pbkdf2, DeriveParams};
pub use rsa::RsaAlgKind;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
pub type RngFn = fn(&mut [u8]) -> std::io::Result<()>;
pub type Result<T> = std::result::Result<T, CryptoError>;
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
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyAlgorithm {
    Aes { mode: AesMode, length_bits: u16 },
    Hmac { hash: HashAlg, length_bits: usize },
    Hkdf,
    Pbkdf2,
    Ec { kind: EcAlgKind, curve: NamedCurve },
    Rsa { kind: RsaAlgKind, modulus_length: u16, public_exponent: Vec<u8>, hash: HashAlg },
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
    fn allowed(&self, ty: KeyType) -> u16 {
        use KeyType::*;
        use KeyUsages as U;
        match (self, ty) {
            (Self::Aes { mode: AesMode::Kw, .. }, Secret) => U::WRAP_KEY | U::UNWRAP_KEY,
            (Self::Aes { .. }, Secret) => U::ENCRYPT | U::DECRYPT | U::WRAP_KEY | U::UNWRAP_KEY,
            (Self::Hmac { .. }, Secret) => U::SIGN | U::VERIFY,
            (Self::Hkdf | Self::Pbkdf2, Secret) | (Self::Ec { kind: EcAlgKind::Ecdh, .. }, Private) => {
                U::DERIVE_BITS | U::DERIVE_KEY
            }
            (
                Self::Ec { kind: EcAlgKind::Ecdsa, .. } | Self::Rsa { kind: RsaAlgKind::Pkcs1 | RsaAlgKind::Pss, .. },
                Private,
            ) => U::SIGN,
            (
                Self::Ec { kind: EcAlgKind::Ecdsa, .. } | Self::Rsa { kind: RsaAlgKind::Pkcs1 | RsaAlgKind::Pss, .. },
                Public,
            ) => U::VERIFY,
            (Self::Rsa { kind: RsaAlgKind::Oaep, .. }, Public) => U::ENCRYPT | U::WRAP_KEY,
            (Self::Rsa { kind: RsaAlgKind::Oaep, .. }, Private) => U::DECRYPT | U::UNWRAP_KEY,
            _ => 0,
        }
    }
    pub fn secret_bits(&self) -> Result<usize> {
        match *self {
            Self::Aes { length_bits: n @ (128 | 192 | 256), .. } => Ok(n as usize),
            Self::Hmac { length_bits: 0, hash } => Ok(hash.block_len() * 8),
            Self::Hmac { length_bits, .. } if length_bits.div_ceil(8) <= MAX_BYTES => Ok(length_bits),
            _ => Err(OP),
        }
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
        let bad = CryptoError::SyntaxError("Invalid key usages");
        let public = params.allowed(KeyType::Public);
        let private = params.allowed(KeyType::Private);
        if public | private != 0 {
            if usages.0 & !(public | private) != 0 || usages.0 & private == 0 {
                return Err(bad);
            }
            let (public_material, private_material) = match params {
                KeyAlgorithm::Ec { curve, .. } => ec::generate(*curve, rng)?,
                KeyAlgorithm::Rsa { modulus_length, public_exponent, .. } => {
                    rsa::generate(*modulus_length, public_exponent, rng, self)?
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
        let bits = params.secret_bits()?;
        if usages.0 == 0 || usages.0 & !params.allowed(KeyType::Secret) != 0 {
            return Err(bad);
        }
        let mut secret = SecretBytes(vec![0; bits.div_ceil(8)]);
        random(rng, &mut secret.0)?;
        if bits % 8 != 0 {
            *secret.0.last_mut().unwrap() &= 0xff << (8 - bits % 8);
        }
        let mut algorithm = params.clone();
        if let KeyAlgorithm::Hmac { length_bits, .. } = &mut algorithm {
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
    Ecdsa(HashAlg),
    Pkcs1,
    Pss { salt_length: usize },
}
pub fn sign(k: &StoredCryptoKey, p: &SignParams, data: &[u8], rng: RngFn) -> Result<Vec<u8>> {
    k.check(KeyUsages::SIGN)?;
    match (&k.algorithm, p, &k.material) {
        (KeyAlgorithm::Hmac { hash, .. }, SignParams::Hmac, _) => Ok(hmac(*hash, k.secret()?, &[data])),
        (
            KeyAlgorithm::Ec { kind: EcAlgKind::Ecdsa, curve },
            SignParams::Ecdsa(hash),
            KeyMaterial::EcPrivate { d, .. },
        ) => ec::sign(*curve, *hash, d.as_bytes(), data),
        (KeyAlgorithm::Rsa { kind, hash, .. }, _, _) => rsa::sign(&k.material, *kind, *hash, p, data, rng),
        _ => Err(ACCESS),
    }
}
pub fn verify(k: &StoredCryptoKey, p: &SignParams, sig: &[u8], data: &[u8]) -> Result<bool> {
    k.check(KeyUsages::VERIFY)?;
    match (&k.algorithm, p, &k.material) {
        (KeyAlgorithm::Hmac { hash, .. }, SignParams::Hmac, _) => Ok(ct_eq(&hmac(*hash, k.secret()?, &[data]), sig)),
        (
            KeyAlgorithm::Ec { kind: EcAlgKind::Ecdsa, curve },
            SignParams::Ecdsa(hash),
            KeyMaterial::EcPublic { point_uncompressed, .. },
        ) => Ok(ec::verify(*curve, *hash, point_uncompressed, sig, data)),
        (KeyAlgorithm::Rsa { kind, hash, .. }, _, _) => rsa::verify(&k.material, *kind, *hash, p, sig, data),
        _ => Err(ACCESS),
    }
}
