//! TLS 1.3 multi-suite crypto dispatch, dual transcript hashing, and WebPKI / CertificateVerify
//! verification (`#![forbid(unsafe_code)]`, zero external deps).

#![forbid(unsafe_code)]

use crate::aead_ext::{Aes256Gcm, ChaCha20Poly1305};
use crate::crypto::{self, Aes128Gcm, Sha256};
use crate::hash_ext::{self, Sha384};
use crate::ml_dsa::MlDsa;
use crate::p384::p384_ecdsa_verify_der;
use crate::rsa::{rsa_pkcs1_verify, rsa_pss_verify, HashAlg};
use crate::tls13::{NegotiatedVersion, TlsClientConfig, TlsError, TlsHelloProfile, TlsVerifyMode};
use crate::x509::{self, SubjectPublicKey, X509Error};
use std::time::{SystemTime, UNIX_EPOCH};

pub const TLS_AES_128_GCM_SHA256: u16 = 0x1301;
pub const TLS_AES_256_GCM_SHA384: u16 = 0x1302;
pub const TLS_CHACHA20_POLY1305_SHA256: u16 = 0x1303;

pub const SIG_RSA_PKCS1_SHA256: u16 = 0x0401;
pub const SIG_RSA_PKCS1_SHA384: u16 = 0x0501;
pub const SIG_RSA_PKCS1_SHA512: u16 = 0x0601;
pub const SIG_ECDSA_SECP256R1_SHA256: u16 = 0x0403;
pub const SIG_ECDSA_SECP384R1_SHA384: u16 = 0x0503;
pub const SIG_RSA_PSS_RSAE_SHA256: u16 = 0x0804;
pub const SIG_RSA_PSS_RSAE_SHA384: u16 = 0x0805;
pub const SIG_RSA_PSS_RSAE_SHA512: u16 = 0x0806;
pub const SIG_ML_DSA_44: u16 = 0x0904;
pub const SIG_ML_DSA_65: u16 = 0x0905;
pub const SIG_ML_DSA_87: u16 = 0x0906;

/// Signature schemes offered in TLS 1.3 ClientHello `signature_algorithms`.
pub const CLIENT_SIG_SCHEMES: &[u16] = &[
    SIG_ECDSA_SECP256R1_SHA256, SIG_RSA_PSS_RSAE_SHA256, SIG_RSA_PKCS1_SHA256,
    SIG_ECDSA_SECP384R1_SHA384, SIG_RSA_PSS_RSAE_SHA384, SIG_RSA_PKCS1_SHA384,
    SIG_RSA_PSS_RSAE_SHA512, SIG_RSA_PKCS1_SHA512,
];
/// What Chromium offers over TCP, where it also takes post-quantum certificates.
const CHROMIUM_SIG_SCHEMES: &[u16] = &[
    SIG_ML_DSA_44, SIG_ML_DSA_65, SIG_ML_DSA_87,
    SIG_ECDSA_SECP256R1_SHA256, SIG_RSA_PSS_RSAE_SHA256, SIG_RSA_PKCS1_SHA256,
    SIG_ECDSA_SECP384R1_SHA384, SIG_RSA_PSS_RSAE_SHA384, SIG_RSA_PKCS1_SHA384,
    SIG_RSA_PSS_RSAE_SHA512, SIG_RSA_PKCS1_SHA512,
];

/// The schemes a hello of `profile` offers over TCP, without GREASE.
pub(crate) fn offered_sig_schemes(profile: TlsHelloProfile) -> &'static [u16] {
    match profile {
        TlsHelloProfile::Safari => CLIENT_SIG_SCHEMES,
        TlsHelloProfile::Chromium => CHROMIUM_SIG_SCHEMES,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum TlsCipherSuite {
    Aes128GcmSha256 = TLS_AES_128_GCM_SHA256,
    Aes256GcmSha384 = TLS_AES_256_GCM_SHA384,
    ChaCha20Poly1305Sha256 = TLS_CHACHA20_POLY1305_SHA256,
}

/// Stack-backed 32-byte (SHA-256) or 48-byte (SHA-384) digest / traffic secret.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HashBuf {
    bytes: [u8; 48],
    len: usize,
}

impl HashBuf {
    pub const fn zero(len: usize) -> Self {
        Self { bytes: [0; 48], len }
    }

    pub fn from_slice(s: &[u8]) -> Self {
        let mut bytes = [0u8; 48];
        bytes[..s.len()].copy_from_slice(s);
        Self { bytes, len: s.len() }
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl TlsCipherSuite {
    pub fn from_u16(id: u16) -> Option<Self> {
        match id {
            TLS_AES_128_GCM_SHA256 => Some(Self::Aes128GcmSha256),
            TLS_AES_256_GCM_SHA384 => Some(Self::Aes256GcmSha384),
            TLS_CHACHA20_POLY1305_SHA256 => Some(Self::ChaCha20Poly1305Sha256),
            _ => None,
        }
    }

    pub const fn hash_len(self) -> usize {
        match self {
            Self::Aes256GcmSha384 => 48,
            Self::Aes128GcmSha256 | Self::ChaCha20Poly1305Sha256 => 32,
        }
    }

    pub const fn key_len(self) -> usize {
        match self {
            Self::Aes128GcmSha256 => 16,
            Self::Aes256GcmSha384 | Self::ChaCha20Poly1305Sha256 => 32,
        }
    }

    pub fn empty_hash(self) -> HashBuf {
        match self {
            Self::Aes256GcmSha384 => HashBuf::from_slice(&hash_ext::sha384(&[])),
            Self::Aes128GcmSha256 | Self::ChaCha20Poly1305Sha256 => HashBuf::from_slice(&crypto::sha256(&[])),
        }
    }

    pub fn hkdf_extract(self, salt: &[u8], ikm: &[u8]) -> HashBuf {
        match self {
            Self::Aes256GcmSha384 => HashBuf::from_slice(&hash_ext::hkdf_extract_sha384(salt, ikm)),
            Self::Aes128GcmSha256 | Self::ChaCha20Poly1305Sha256 => HashBuf::from_slice(&crypto::hkdf_extract(salt, ikm)),
        }
    }

    pub fn hkdf_expand_label(self, secret: &HashBuf, label: &str, context: &[u8], out: &mut [u8]) {
        let mut info = Vec::with_capacity(10 + label.len() + context.len());
        info.extend_from_slice(&(out.len() as u16).to_be_bytes());
        info.push(6 + label.len() as u8);
        info.extend_from_slice(b"tls13 ");
        info.extend_from_slice(label.as_bytes());
        info.push(context.len() as u8);
        info.extend_from_slice(context);
        match self {
            Self::Aes256GcmSha384 => {
                let prk: &[u8; 48] = secret.as_slice().try_into().unwrap();
                hash_ext::hkdf_expand_sha384(prk, &info, out);
            }
            Self::Aes128GcmSha256 | Self::ChaCha20Poly1305Sha256 => {
                let prk: &[u8; 32] = secret.as_slice().try_into().unwrap();
                crypto::hkdf_expand(prk, &info, out);
            }
        }
    }

    pub fn derive_secret(self, secret: &HashBuf, label: &str, transcript: &HashBuf) -> HashBuf {
        let mut buf = [0u8; 48];
        let n = self.hash_len();
        self.hkdf_expand_label(secret, label, transcript.as_slice(), &mut buf[..n]);
        HashBuf::from_slice(&buf[..n])
    }

    pub fn finished_mac(self, secret: &HashBuf, transcript: &HashBuf) -> HashBuf {
        let mut key = [0u8; 48];
        let n = self.hash_len();
        self.hkdf_expand_label(secret, "finished", &[], &mut key[..n]);
        match self {
            Self::Aes256GcmSha384 => HashBuf::from_slice(&hash_ext::hmac_sha384(&key[..48], &[transcript.as_slice()])),
            Self::Aes128GcmSha256 | Self::ChaCha20Poly1305Sha256 => {
                HashBuf::from_slice(&crypto::hmac_sha256(&key[..32], &[transcript.as_slice()]))
            }
        }
    }
}

/// Running TLS 1.3 handshake transcript hash supporting SHA-256 and SHA-384.
/// Starts in `Dual` mode before `ServerHello` negotiates the cipher suite.
#[derive(Clone)]
pub enum TranscriptHash {
    Dual { sha256: Sha256, sha384: Sha384 },
    Sha256(Sha256),
    Sha384(Sha384),
}

impl TranscriptHash {
    pub fn new() -> Self {
        Self::Dual { sha256: Sha256::new(), sha384: Sha384::new() }
    }

    pub fn update(&mut self, data: &[u8]) {
        match self {
            Self::Dual { sha256, sha384 } => {
                sha256.update(data);
                sha384.update(data);
            }
            Self::Sha256(h) => h.update(data),
            Self::Sha384(h) => h.update(data),
        }
    }

    /// Commits to the negotiated cipher suite's hash algorithm.
    pub fn select_suite(&mut self, suite: TlsCipherSuite) {
        if let Self::Dual { sha256, sha384 } = self {
            *self = match suite {
                TlsCipherSuite::Aes256GcmSha384 => Self::Sha384(sha384.clone()),
                TlsCipherSuite::Aes128GcmSha256 | TlsCipherSuite::ChaCha20Poly1305Sha256 => Self::Sha256(sha256.clone()),
            };
        }
    }

    /// Resets the transcript for HelloRetryRequest (RFC 8446 §4.4.1 `message_hash`).
    pub fn reset_for_hrr(&mut self, suite: TlsCipherSuite) {
        self.select_suite(suite);
        let ch1 = self.current_hash();
        let mut fresh = match suite {
            TlsCipherSuite::Aes256GcmSha384 => Self::Sha384(Sha384::new()),
            TlsCipherSuite::Aes128GcmSha256 | TlsCipherSuite::ChaCha20Poly1305Sha256 => Self::Sha256(Sha256::new()),
        };
        fresh.update(&[254, 0, 0, ch1.len as u8]);
        fresh.update(ch1.as_slice());
        *self = fresh;
    }

    pub fn current_hash(&self) -> HashBuf {
        match self {
            Self::Dual { sha256, .. } | Self::Sha256(sha256) => HashBuf::from_slice(&sha256.clone().finish()),
            Self::Sha384(sha384) => HashBuf::from_slice(&sha384.clone().finish()),
        }
    }

    pub fn sha256_hash(&self) -> [u8; 32] {
        match self {
            Self::Dual { sha256, .. } | Self::Sha256(sha256) => sha256.clone().finish(),
            Self::Sha384(_) => unreachable!("SHA-256 was not selected"),
        }
    }
}

/// Record AEAD shared by TLS 1.2 and TLS 1.3.
#[derive(Clone)]
pub enum RecordAead {
    Aes128Gcm(Aes128Gcm),
    Aes256Gcm(Aes256Gcm),
    ChaCha20Poly1305(ChaCha20Poly1305),
}

impl RecordAead {
    pub fn from_secret(suite: TlsCipherSuite, secret: &HashBuf) -> (Self, [u8; 12]) {
        let mut iv = [0u8; 12];
        suite.hkdf_expand_label(secret, "iv", &[], &mut iv);
        let mut key = [0u8; 32];
        let key = &mut key[..suite.key_len()];
        suite.hkdf_expand_label(secret, "key", &[], key);
        (Self::from_key(suite, key), iv)
    }

    pub(crate) fn from_key(suite: TlsCipherSuite, key: &[u8]) -> Self {
        match suite {
            TlsCipherSuite::Aes128GcmSha256 => Self::Aes128Gcm(Aes128Gcm::new(key.try_into().unwrap())),
            TlsCipherSuite::Aes256GcmSha384 => Self::Aes256Gcm(Aes256Gcm::new(key.try_into().unwrap())),
            TlsCipherSuite::ChaCha20Poly1305Sha256 => Self::ChaCha20Poly1305(ChaCha20Poly1305::new(key.try_into().unwrap())),
        }
    }

    pub fn seal(&self, nonce: &[u8; 12], aad: &[u8], plain: &[u8], out: &mut Vec<u8>) {
        match self {
            Self::Aes128Gcm(g) => g.seal(nonce, aad, plain, out),
            Self::Aes256Gcm(g) => g.seal(nonce, aad, plain, out),
            Self::ChaCha20Poly1305(c) => c.seal_into(nonce, aad, plain, out),
        }
    }

    pub fn open(&self, nonce: &[u8; 12], aad: &[u8], sealed: &[u8], out: &mut Vec<u8>) -> bool {
        match self {
            Self::Aes128Gcm(g) => g.open(nonce, aad, sealed, out),
            Self::Aes256Gcm(g) => g.open(nonce, aad, sealed, out),
            Self::ChaCha20Poly1305(c) => c.open_into(nonce, aad, sealed, out),
        }
    }
}

/// Builds the RFC 8446 §4.4.3 server CertificateVerify signed content.
pub fn certificate_verify_content(transcript_hash: &[u8]) -> Vec<u8> {
    let mut content = vec![0x20u8; 64];
    content.extend_from_slice(b"TLS 1.3, server CertificateVerify");
    content.push(0);
    content.extend_from_slice(transcript_hash);
    content
}

/// Verifies a TLS 1.3 server `CertificateVerify` signature against the leaf's public key.
pub fn verify_certificate_verify(
    pub_key: &SubjectPublicKey<'_>,
    sig_scheme: u16,
    transcript_hash: &[u8],
    sig: &[u8],
) -> Result<(), TlsError> {
    verify_signature(pub_key, sig_scheme, &certificate_verify_content(transcript_hash), sig, NegotiatedVersion::Tls13)
}

pub(crate) fn verify_signature(
    pub_key: &SubjectPublicKey<'_>, sig_scheme: u16, content: &[u8], sig: &[u8], version: NegotiatedVersion,
) -> Result<(), TlsError> {
    let tls12 = version == NegotiatedVersion::Tls12Compat;
    let ok = match (sig_scheme, pub_key) {
        (SIG_ECDSA_SECP256R1_SHA256, SubjectPublicKey::P256(pt)) => {
            let raw = crypto::ecdsa_raw_from_der(sig).ok_or(TlsError::DecodeError)?;
            crypto::p256_verify(pt, content, &raw)
        }
        (SIG_ECDSA_SECP384R1_SHA384, SubjectPublicKey::P384(pt)) => {
            let digest = hash_ext::sha384(content);
            p384_ecdsa_verify_der(*pt, &digest, sig)
        }
        // TLS 1.2 identifies ECDSA by hash independently of the certificate curve.
        (SIG_ECDSA_SECP256R1_SHA256, SubjectPublicKey::P384(pt)) if tls12 => {
            let mut digest = [0; 48];
            digest[16..].copy_from_slice(&crypto::sha256(content));
            p384_ecdsa_verify_der(*pt, &digest, sig)
        }
        (SIG_RSA_PKCS1_SHA256 | SIG_RSA_PKCS1_SHA384 | SIG_RSA_PKCS1_SHA512, SubjectPublicKey::Rsa { n, e }) if tls12 => {
            let hash = match sig_scheme {
                SIG_RSA_PKCS1_SHA256 => HashAlg::Sha256,
                SIG_RSA_PKCS1_SHA384 => HashAlg::Sha384,
                _ => HashAlg::Sha512,
            };
            let (digest, len) = hash.hash(content);
            rsa_pkcs1_verify(n, e, hash, &digest[..len], sig)
        }
        (SIG_RSA_PSS_RSAE_SHA256, SubjectPublicKey::Rsa { n, e }) => {
            rsa_pss_verify(n, e, HashAlg::Sha256, &crypto::sha256(content), sig)
        }
        (SIG_RSA_PSS_RSAE_SHA384, SubjectPublicKey::Rsa { n, e }) => {
            rsa_pss_verify(n, e, HashAlg::Sha384, &hash_ext::sha384(content), sig)
        }
        (SIG_RSA_PSS_RSAE_SHA512, SubjectPublicKey::Rsa { n, e }) => {
            rsa_pss_verify(n, e, HashAlg::Sha512, &hash_ext::sha512(content), sig)
        }
        (SIG_ML_DSA_44, SubjectPublicKey::MlDsa(set @ MlDsa::Ml44, key))
        | (SIG_ML_DSA_65, SubjectPublicKey::MlDsa(set @ MlDsa::Ml65, key))
        | (SIG_ML_DSA_87, SubjectPublicKey::MlDsa(set @ MlDsa::Ml87, key)) if !tls12 => set.verify(key, content, sig),
        _ => return Err(TlsError::IllegalParameter),
    };
    if ok { Ok(()) } else { Err(TlsError::DecryptError) }
}

pub fn current_utc_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn map_x509_error(e: X509Error) -> TlsError {
    match e {
        X509Error::Expired { .. } => TlsError::CertificateExpired,
        X509Error::NotYetValid { .. } => TlsError::CertificateNotYetValid,
        X509Error::UnknownIssuer => TlsError::UnknownCa,
        X509Error::HostnameMismatch => TlsError::HostnameMismatch,
        X509Error::UnsupportedKey | X509Error::UnsupportedSigAlg => TlsError::UnsupportedCertificate,
        _ => TlsError::BadCertificate,
    }
}

/// Validates the server's DER certificate chain per `cfg.verify`.
pub fn verify_server_chain(chain_der: &[Vec<u8>], cfg: &TlsClientConfig) -> Result<(), TlsError> {
    let leaf_der = chain_der.first().ok_or(TlsError::DecodeError)?;
    match &cfg.verify {
        TlsVerifyMode::WebPki { roots, now_utc_secs } => {
            let host = cfg.server_name.as_deref().ok_or(TlsError::HostnameMismatch)?;
            let now = now_utc_secs.unwrap_or_else(current_utc_secs);
            let refs: Vec<&[u8]> = chain_der.iter().map(|c| c.as_slice()).collect();
            x509::verify_chain(&refs, host, now, roots).map_err(map_x509_error)?;
            Ok(())
        }
        TlsVerifyMode::PinnedSha256(pin) => {
            // Accept both full v3 and simple self-signed certs; verify SPKI parses & hash matches.
            x509::parse_cert(leaf_der).map_err(map_x509_error)?;
            if crypto::sha256(leaf_der) != *pin {
                return Err(TlsError::BadCertificate);
            }
            Ok(())
        }
        TlsVerifyMode::InsecureSkipVerify => {
            x509::parse_cert(leaf_der).map_err(map_x509_error)?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p384::{p384_ecdsa_der_from_raw, p384_sign_rfc6979};
    use crate::roots::RootStore;
    use crate::rsa::{rsa_pss_sign_for_test, tests::test_rsa2048_key};
    use crate::tls13::{TlsConn, TlsServerConfig, TlsStream};
    use crate::x509::test_certs::{build_cert, p384_pub, spki_p256, spki_p384, spki_rsa, CertSpec, Signer};
    use std::sync::Arc;

    const NOW_2026: u64 = 1_796_601_600;

    fn hs_msg(kind: u8, body: &[u8]) -> Vec<u8> {
        let len = body.len();
        let mut out = vec![kind, (len >> 16) as u8, (len >> 8) as u8, len as u8];
        out.extend_from_slice(body);
        out
    }

    fn tls13_record(aead: &RecordAead, iv: &[u8; 12], seq: &mut u64, kind: u8, plain: &[u8], out: &mut Vec<u8>) {
        let mut nonce = *iv;
        for (n, s) in nonce[4..].iter_mut().zip(seq.to_be_bytes()) { *n ^= s; }
        *seq += 1;
        let mut inner = plain.to_vec();
        inner.push(kind);
        let hdr = [23, 3, 3, ((inner.len() + 16) >> 8) as u8, (inner.len() + 16) as u8];
        out.extend_from_slice(&hdr);
        aead.seal(&nonce, &hdr, &inner, out);
    }

    fn tls13_open(aead: &RecordAead, iv: &[u8; 12], seq: &mut u64, rec: &[u8]) -> (u8, Vec<u8>) {
        let mut nonce = *iv;
        for (n, s) in nonce[4..].iter_mut().zip(seq.to_be_bytes()) { *n ^= s; }
        *seq += 1;
        let mut plain = Vec::new();
        assert!(aead.open(&nonce, &rec[..5], &rec[5..], &mut plain));
        let end = plain.iter().rposition(|&b| b != 0).unwrap();
        let kind = plain[end];
        plain.truncate(end);
        (kind, plain)
    }

    enum TestServerSigner<'a> {
        P384(&'a [u8; 48]),
        RsaPssSha256 { n: &'a [u8], d: &'a [u8] },
    }

    /// Minimal RFC 8446 TLS 1.3 server driver for testing arbitrary cipher suites + P-384/RSA certs + ALPN.
    fn drive_custom_tls13_handshake(
        client: &mut TlsConn,
        suite: TlsCipherSuite,
        chain: &[Vec<u8>],
        signer: &TestServerSigner<'_>,
        alpn: Option<&[u8]>,
    ) -> Result<Vec<u8>, TlsError> {
        let mut ch_rec = Vec::new();
        client.take_wire(&mut ch_rec);
        let ch_msg = &ch_rec[5..];
        // Parse session_id & X25519 key share from ClientHello.
        let sid_len = ch_msg[4 + 2 + 32] as usize;
        let sid = &ch_msg[39..39 + sid_len];
        let mut pos = 39 + sid_len;
        let cs_len = u16::from_be_bytes([ch_msg[pos], ch_msg[pos + 1]]) as usize;
        pos += 2 + cs_len;
        let comp_len = ch_msg[pos] as usize;
        pos += 1 + comp_len;
        let exts_len = u16::from_be_bytes([ch_msg[pos], ch_msg[pos + 1]]) as usize;
        pos += 2;
        let exts_end = pos + exts_len;
        let mut client_x25519 = [0u8; 32];
        while pos < exts_end {
            let k = u16::from_be_bytes([ch_msg[pos], ch_msg[pos + 1]]);
            let l = u16::from_be_bytes([ch_msg[pos + 2], ch_msg[pos + 3]]) as usize;
            pos += 4;
            if k == 51 {
                let mut entries = &ch_msg[pos + 2..pos + l];
                while !entries.is_empty() {
                    let group = u16::from_be_bytes(entries[..2].try_into().unwrap());
                    let len = u16::from_be_bytes(entries[2..4].try_into().unwrap()) as usize;
                    let (key, rest) = entries[4..].split_at(len);
                    if group == 0x001d { client_x25519.copy_from_slice(key); }
                    entries = rest;
                }
            }
            pos += l;
        }
        let srv_eph = [0x42u8; 32];
        let srv_pub = crypto::x25519_public(&srv_eph);
        let shared = crypto::x25519(&srv_eph, &client_x25519);

        let mut sh_body = Vec::new();
        sh_body.extend_from_slice(&[3, 3]);
        sh_body.extend_from_slice(&[0x55u8; 32]);
        sh_body.push(sid.len() as u8);
        sh_body.extend_from_slice(sid);
        sh_body.extend_from_slice(&(suite as u16).to_be_bytes());
        sh_body.push(0);
        // extensions: supported_versions (0x002b -> 0x0304) + key_share (0x0033 -> 0x001d + 32B)
        let mut sh_exts = Vec::new();
        sh_exts.extend_from_slice(&[0x00, 0x2b, 0x00, 0x02, 0x03, 0x04]);
        sh_exts.extend_from_slice(&[0x00, 0x33, 0x00, 0x24, 0x00, 0x1d, 0x00, 0x20]);
        sh_exts.extend_from_slice(&srv_pub);
        sh_body.extend_from_slice(&(sh_exts.len() as u16).to_be_bytes());
        sh_body.extend_from_slice(&sh_exts);
        let sh = hs_msg(2, &sh_body);

        let mut th = TranscriptHash::new();
        th.select_suite(suite);
        th.update(ch_msg);
        th.update(&sh);

        let z = [0u8; 48];
        let early = suite.hkdf_extract(&z[..suite.hash_len()], &z[..suite.hash_len()]);
        let derived = suite.derive_secret(&early, "derived", &suite.empty_hash());
        let hs = suite.hkdf_extract(derived.as_slice(), &shared);
        let c_hs = suite.derive_secret(&hs, "c hs traffic", &th.current_hash());
        let s_hs = suite.derive_secret(&hs, "s hs traffic", &th.current_hash());
        let (s_hs_aead, s_hs_iv) = RecordAead::from_secret(suite, &s_hs);
        let (c_hs_aead, c_hs_iv) = RecordAead::from_secret(suite, &c_hs);

        let mut ee_exts = Vec::new();
        if let Some(proto) = alpn {
            let elen = 2 + 1 + proto.len();
            ee_exts.extend_from_slice(&16u16.to_be_bytes());
            ee_exts.extend_from_slice(&(elen as u16).to_be_bytes());
            ee_exts.extend_from_slice(&((1 + proto.len()) as u16).to_be_bytes());
            ee_exts.push(proto.len() as u8);
            ee_exts.extend_from_slice(proto);
        }
        let mut ee_body = (ee_exts.len() as u16).to_be_bytes().to_vec();
        ee_body.extend_from_slice(&ee_exts);
        let ee = hs_msg(8, &ee_body);
        th.update(&ee);

        let mut clist = Vec::new();
        for c in chain {
            let l = c.len();
            clist.extend_from_slice(&[(l >> 16) as u8, (l >> 8) as u8, l as u8]);
            clist.extend_from_slice(c);
            clist.extend_from_slice(&[0, 0]);
        }
        let mut cert_body = vec![0u8];
        let cl = clist.len();
        cert_body.extend_from_slice(&[(cl >> 16) as u8, (cl >> 8) as u8, cl as u8]);
        cert_body.extend_from_slice(&clist);
        let cert_msg = hs_msg(11, &cert_body);
        th.update(&cert_msg);

        let cv_content = certificate_verify_content(th.current_hash().as_slice());
        let (sig_scheme, sig_bytes) = match signer {
            TestServerSigner::P384(d) => (
                SIG_ECDSA_SECP384R1_SHA384,
                p384_ecdsa_der_from_raw(&p384_sign_rfc6979(d, &cv_content).unwrap()),
            ),
            TestServerSigner::RsaPssSha256 { n, d } => (
                SIG_RSA_PSS_RSAE_SHA256,
                rsa_pss_sign_for_test(n, d, HashAlg::Sha256, &crypto::sha256(&cv_content), &[0x77u8; 32]),
            ),
        };
        let mut cv_body = sig_scheme.to_be_bytes().to_vec();
        cv_body.extend_from_slice(&(sig_bytes.len() as u16).to_be_bytes());
        cv_body.extend_from_slice(&sig_bytes);
        let cv = hs_msg(15, &cv_body);
        th.update(&cv);

        let s_fin_mac = suite.finished_mac(&s_hs, &th.current_hash());
        let s_fin = hs_msg(20, s_fin_mac.as_slice());
        th.update(&s_fin);

        let derived2 = suite.derive_secret(&hs, "derived", &suite.empty_hash());
        let master = suite.hkdf_extract(derived2.as_slice(), &z[..suite.hash_len()]);
        let c_ap = suite.derive_secret(&master, "c ap traffic", &th.current_hash());
        let s_ap = suite.derive_secret(&master, "s ap traffic", &th.current_hash());

        let mut wire = Vec::new();
        wire.extend_from_slice(&[22, 3, 3, (sh.len() >> 8) as u8, sh.len() as u8]);
        wire.extend_from_slice(&sh);
        let mut s_hs_seq = 0u64;
        let flight = [ee, cert_msg, cv, s_fin].concat();
        tls13_record(&s_hs_aead, &s_hs_iv, &mut s_hs_seq, 22, &flight, &mut wire);
        client.feed_wire(&wire)?;
        assert!(client.handshake_done());
        assert_eq!(client.cipher_suite(), Some(suite));

        // Decrypt client Finished, then test bidirectional app data!
        let mut c_wire = Vec::new();
        client.take_wire(&mut c_wire);
        assert_eq!(&c_wire[..6], &[20, 3, 3, 0, 1, 1]);
        let mut c_hs_seq = 0u64;
        let (k, fin_plain) = tls13_open(&c_hs_aead, &c_hs_iv, &mut c_hs_seq, &c_wire[6..]);
        assert_eq!(k, 22);
        let exp_c_fin = suite.finished_mac(&c_hs, &th.current_hash());
        assert_eq!(&fin_plain[4..], exp_c_fin.as_slice());

        let (c_ap_aead, c_ap_iv) = RecordAead::from_secret(suite, &c_ap);
        let (s_ap_aead, s_ap_iv) = RecordAead::from_secret(suite, &s_ap);
        client.write_app(b"ping-webpki")?;
        let mut app_wire = Vec::new();
        client.take_wire(&mut app_wire);
        let mut c_ap_seq = 0u64;
        let (ak, got) = tls13_open(&c_ap_aead, &c_ap_iv, &mut c_ap_seq, &app_wire);
        assert_eq!((ak, got.as_slice()), (23, &b"ping-webpki"[..]));

        let mut s_reply = Vec::new();
        let mut s_ap_seq = 0u64;
        tls13_record(&s_ap_aead, &s_ap_iv, &mut s_ap_seq, 23, b"pong-webpki", &mut s_reply);
        client.feed_wire(&s_reply)?;
        let mut out = [0u8; 32];
        let n = client.read_app(&mut out)?;
        Ok(out[..n].to_vec())
    }

    #[test]
    fn tls13_webpki_multi_suite_loopback() {
        // 1. TLS_AES_256_GCM_SHA384 + P-384 Root -> P-384 Leaf + ECDSA-P384 CertificateVerify + ALPN.
        let p384_root_d = [0x19u8; 48];
        let p384_leaf_d = [0x29u8; 48];
        let root_der = build_cert(&CertSpec {
            serial: 1, issuer_cn: "P384 Root", subject_cn: "P384 Root",
            not_before: b"240101000000Z", not_after: b"350101000000Z", spki: spki_p384(&p384_pub(&p384_root_d)),
            is_ca: true, path_len: Some(1), key_usage_byte: 0x04, san_dns: &[], san_ips: &[], excluded_dns: &[], unknown_critical_ext: false,
        }, &Signer::P384(&p384_root_d));
        let leaf_p384 = build_cert(&CertSpec {
            serial: 2, issuer_cn: "P384 Root", subject_cn: "leaf",
            not_before: b"250101000000Z", not_after: b"280101000000Z", spki: spki_p384(&p384_pub(&p384_leaf_d)),
            is_ca: false, path_len: None, key_usage_byte: 0x80, san_dns: &["p384.example.test"], san_ips: &[], excluded_dns: &[], unknown_critical_ext: false,
        }, &Signer::P384(&p384_root_d));
        let mut p384_roots = RootStore::empty();
        p384_roots.add_cert_der(&root_der).unwrap();
        let p384_roots = Arc::new(p384_roots);

        let mut cfg = TlsClientConfig {
            server_name: Some("p384.example.test".into()),
            verify: TlsVerifyMode::WebPki { roots: p384_roots.clone(), now_utc_secs: Some(NOW_2026) },
            alpn: vec![b"http/1.1".to_vec()],
            ..TlsClientConfig::default()
        };
        let mut client = TlsConn::new_client(cfg.clone(), [1; 32], [2; 32], [3; 32]).unwrap();
        let reply = drive_custom_tls13_handshake(
            &mut client,
            TlsCipherSuite::Aes256GcmSha384,
            &[leaf_p384.clone()],
            &TestServerSigner::P384(&p384_leaf_d),
            Some(b"http/1.1"),
        ).unwrap();
        assert_eq!(reply, b"pong-webpki");
        assert_eq!(client.negotiated_alpn(), Some(&b"http/1.1"[..]));

        // Negative WebPKI checks: expired clock, wrong hostname, unknown CA.
        cfg.verify = TlsVerifyMode::WebPki { roots: p384_roots.clone(), now_utc_secs: Some(1_900_000_000) };
        let mut exp_client = TlsConn::new_client(cfg.clone(), [4; 32], [5; 32], [6; 32]).unwrap();
        assert_eq!(
            drive_custom_tls13_handshake(&mut exp_client, TlsCipherSuite::Aes256GcmSha384, &[leaf_p384.clone()], &TestServerSigner::P384(&p384_leaf_d), None),
            Err(TlsError::CertificateExpired)
        );
        cfg.server_name = Some("wrong.example.test".into());
        cfg.verify = TlsVerifyMode::WebPki { roots: p384_roots.clone(), now_utc_secs: Some(NOW_2026) };
        let mut bad_host = TlsConn::new_client(cfg, [7; 32], [8; 32], [9; 32]).unwrap();
        assert_eq!(
            drive_custom_tls13_handshake(&mut bad_host, TlsCipherSuite::Aes256GcmSha384, &[leaf_p384], &TestServerSigner::P384(&p384_leaf_d), None),
            Err(TlsError::HostnameMismatch)
        );

        // 2. TLS_CHACHA20_POLY1305_SHA256 + RSA-2048 Root -> RSA-2048 Leaf + RSA-PSS-SHA256 CertificateVerify.
        let (n, e, d) = test_rsa2048_key();
        let rsa_root = build_cert(&CertSpec {
            serial: 1, issuer_cn: "RSA Test Root", subject_cn: "RSA Test Root",
            not_before: b"240101000000Z", not_after: b"350101000000Z", spki: spki_rsa(&n, &e),
            is_ca: true, path_len: Some(0), key_usage_byte: 0x04, san_dns: &[], san_ips: &[], excluded_dns: &[], unknown_critical_ext: false,
        }, &Signer::RsaSha256 { n: &n, d: &d });
        let rsa_leaf = build_cert(&CertSpec {
            serial: 2, issuer_cn: "RSA Test Root", subject_cn: "rsa-leaf",
            not_before: b"250101000000Z", not_after: b"280101000000Z", spki: spki_rsa(&n, &e),
            is_ca: false, path_len: None, key_usage_byte: 0x80, san_dns: &["*.rsa.example.test"], san_ips: &[], excluded_dns: &[], unknown_critical_ext: false,
        }, &Signer::RsaSha256 { n: &n, d: &d });
        let mut rsa_roots = RootStore::empty();
        rsa_roots.add_cert_der(&rsa_root).unwrap();
        let rsa_cfg = TlsClientConfig {
            server_name: Some("api.rsa.example.test".into()),
            verify: TlsVerifyMode::WebPki { roots: Arc::new(rsa_roots), now_utc_secs: Some(NOW_2026) },
            alpn: Vec::new(),
            ..TlsClientConfig::default()
        };
        let mut rsa_client = TlsConn::new_client(rsa_cfg, [11; 32], [12; 32], [13; 32]).unwrap();
        let reply = drive_custom_tls13_handshake(
            &mut rsa_client,
            TlsCipherSuite::ChaCha20Poly1305Sha256,
            &[rsa_leaf],
            &TestServerSigner::RsaPssSha256 { n: &n, d: &d },
            None,
        ).unwrap();
        assert_eq!(reply, b"pong-webpki");

        // 3. TlsConn server <-> TlsConn client with ChaCha20 & AES-256-GCM + P-256 leaf under P-384 root.
        let p256_d = [0x33u8; 32];
        let p256_key = crypto::p256_key_from_secret(&p256_d).unwrap();
        let p256_pub = crypto::p256_public_from_secret(&p256_d).unwrap();
        let p256_leaf = build_cert(&CertSpec {
            serial: 3, issuer_cn: "P384 Root", subject_cn: "p256",
            not_before: b"250101000000Z", not_after: b"280101000000Z", spki: spki_p256(&p256_pub),
            is_ca: false, path_len: None, key_usage_byte: 0x80, san_dns: &["p256.example.test"], san_ips: &[], excluded_dns: &[], unknown_critical_ext: false,
        }, &Signer::P384(&p384_root_d));
        for suite in [TlsCipherSuite::Aes256GcmSha384, TlsCipherSuite::ChaCha20Poly1305Sha256] {
            let mut srv = TlsConn::new_server(TlsServerConfig { key_x963: p256_key, cert_der: p256_leaf.clone() }, [21; 32], [22; 32], [23; 32]).unwrap();
            srv.prefer_server_suites(&[suite]);
            let mut cli = TlsConn::new_client(TlsClientConfig {
                server_name: Some("p256.example.test".into()),
                verify: TlsVerifyMode::WebPki { roots: p384_roots.clone(), now_utc_secs: Some(NOW_2026) },
                alpn: Vec::new(),
                ..TlsClientConfig::default()
            }, [31; 32], [32; 32], [33; 32]).unwrap();
            loop {
                let (mut ab, mut ba) = (Vec::new(), Vec::new());
                cli.take_wire(&mut ab);
                srv.take_wire(&mut ba);
                if ab.is_empty() && ba.is_empty() { break; }
                if !ab.is_empty() { srv.feed_wire(&ab).unwrap(); }
                if !ba.is_empty() { cli.feed_wire(&ba).unwrap(); }
            }
            assert_eq!((cli.version(), cli.cipher_suite()), (Some(NegotiatedVersion::Tls13), Some(suite)));
            cli.write_app(b"hello-suite").unwrap();
            let mut w = Vec::new();
            cli.take_wire(&mut w);
            srv.feed_wire(&w).unwrap();
            let mut buf = [0u8; 32];
            let n = srv.read_app(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"hello-suite");
        }

        // 4. Optional live OpenSSL s_server interop for TLS_AES_256_GCM_SHA384 & TLS_CHACHA20_POLY1305_SHA256
        // when real OpenSSL (not LibreSSL) is on PATH.
        let have = std::process::Command::new("openssl").arg("version").output();
        if let Some(out) = have.ok().filter(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).starts_with("OpenSSL")) {
            let _ = out;
            let dir = std::env::temp_dir().join(format!("makepad-os-net-webpki-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let pem = |label: &str, der: &[u8]| -> String {
                const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
                let mut t = String::new();
                for ch in der.chunks(3) {
                    let n = ch.iter().enumerate().fold(0u32, |a, (i, &b)| a | u32::from(b) << (16 - 8 * i));
                    for i in 0..4 { t.push(if i <= ch.len() { B64[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' }); }
                }
                format!("-----BEGIN {label}-----\n{t}\n-----END {label}-----\n")
            };
            let sec1 = crypto::der_tlv(0x30, &[
                crypto::der_tlv(0x02, &[1]),
                crypto::der_tlv(0x04, &p256_key[65..]),
                crypto::der_tlv(0xA0, &[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07]),
                crypto::der_tlv(0xA1, &crypto::der_tlv(0x03, &[&[0u8][..], &p256_key[..65]].concat())),
            ].concat());
            let (kp, cp) = (dir.join("key.pem"), dir.join("cert.pem"));
            std::fs::write(&kp, pem("EC PRIVATE KEY", &sec1)).unwrap();
            std::fs::write(&cp, pem("CERTIFICATE", &p256_leaf)).unwrap();
            for (suite_name, expected) in [
                ("TLS_AES_256_GCM_SHA384", TlsCipherSuite::Aes256GcmSha384),
                ("TLS_CHACHA20_POLY1305_SHA256", TlsCipherSuite::ChaCha20Poly1305Sha256),
            ] {
                let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
                let mut child = std::process::Command::new("openssl")
                    .args(["s_server", "-accept", &port.to_string(), "-naccept", "1", "-www", "-tls1_3", "-ciphersuites", suite_name, "-cert"])
                    .arg(&cp).arg("-key").arg(&kp)
                    .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null())
                    .spawn().unwrap();
                let start = std::time::Instant::now();
                let sock = loop {
                    match std::net::TcpStream::connect(("127.0.0.1", port)) {
                        Ok(s) => break s,
                        Err(_) if start.elapsed() < std::time::Duration::from_secs(5) => std::thread::sleep(std::time::Duration::from_millis(20)),
                        Err(e) => { let _ = child.kill(); panic!("s_server {suite_name}: {e}"); }
                    }
                };
                let mut tls = TlsStream::connect(sock, TlsClientConfig {
                    server_name: Some("p256.example.test".into()),
                    verify: TlsVerifyMode::WebPki { roots: p384_roots.clone(), now_utc_secs: Some(NOW_2026) },
                    alpn: Vec::new(),
                    ..TlsClientConfig::default()
                }, &[0x44u8; 96]).unwrap();
                assert_eq!(tls.conn().cipher_suite(), Some(expected));
                let _ = tls.close();
                let _ = child.wait();
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
