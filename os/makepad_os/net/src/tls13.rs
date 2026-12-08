//! TLS without I/O: RFC 8446 TLS 1.3, client and server, with `TLS_AES_128_GCM_SHA256`, X25519
//! and P-256 key shares (a HelloRetryRequest when the client guessed another group), ECDSA
//! P-256 certificates, KeyUpdate and close_notify; and a TLS 1.2 server arm for
//! `TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256` (0xC02B, RFC 5246 / 5289 / 7627) for clients that
//! speak no TLS 1.3, sharing the same primitives.
//!
//! `TlsConn` takes bytes from the wire (`feed_wire`) and gives bytes for it (`take_wire`);
//! `TlsStream` drives one over any `Read + Write` (a `std::net::TcpStream`).
//!
//! What a client checks of the server's certificate: its chain to the embedded Mozilla roots,
//! validity and name (`TlsVerifyMode::WebPki`), or the leaf's SHA-256 pin; then the
//! CertificateVerify signature for the leaf's key. The ClientHello (`tls13_hello.rs`) carries
//! the extensions browsers send; a server picks its ALPN protocol with `set_server_alpn`.
//!
//! Records are numbered with 64-bit counters (`checked_add`): a TLS 1.3 connection updates
//! its sending keys every 2^24 records; a counter that would wrap ends the connection.
//!
//! Cost: one P-256 or X25519 key exchange per handshake, plus one ECDSA signature (server) or
//! verification (client); per record one AES-GCM pass over its bytes.

#![forbid(unsafe_code)]

use crate::crypto::{self, Aes128Gcm};
use crate::roots::RootStore;
use crate::tls13_verify::{self, HashBuf, RecordAead, TranscriptHash};
use hello::{
    EXT_ALPN, EXT_COOKIE, EXT_EC_POINT_FORMATS, EXT_EXTENDED_MASTER_SECRET, EXT_KEY_SHARE, EXT_RENEGOTIATION_INFO,
    EXT_SIGNATURE_ALGORITHMS, EXT_SUPPORTED_GROUPS, EXT_SUPPORTED_VERSIONS,
};

/// The ClientHello builder; a file beside this one, so the device's store needs no other root.
#[path = "tls13_hello.rs"]
mod hello;
pub use hello::{decompress_certificate, CertDecompressor, TlsHelloProfile};
pub use crate::tls13_verify::{
    TlsCipherSuite, TLS_AES_128_GCM_SHA256, TLS_AES_256_GCM_SHA384, TLS_CHACHA20_POLY1305_SHA256,
};
use crate::x509;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::{Arc, OnceLock};

/// The embedded Mozilla roots, parsed once per process: every WebPKI config shares them (a
/// fresh parse checks the bundle's CRC over its 71 KiB, slow in debug builds).
fn mozilla_roots() -> Arc<RootStore> {
    static MOZILLA_ROOTS: OnceLock<Arc<RootStore>> = OnceLock::new();
    Arc::clone(MOZILLA_ROOTS.get_or_init(|| Arc::new(RootStore::mozilla_embedded())))
}

pub const TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256: u16 = 0xC02B;
const SCSV_RENEGOTIATION: u16 = 0x00FF;
const GROUP_X25519: u16 = 0x001D;
const GROUP_P256: u16 = 0x0017;
const GROUP_P384: u16 = 0x0018;
const SIG_ECDSA_P256_SHA256: u16 = 0x0403;

const CT_CHANGE_CIPHER_SPEC: u8 = 20;
const CT_ALERT: u8 = 21;
const CT_HANDSHAKE: u8 = 22;
const CT_APPLICATION_DATA: u8 = 23;

const HS_CLIENT_HELLO: u8 = 1;
const HS_SERVER_HELLO: u8 = 2;
const HS_NEW_SESSION_TICKET: u8 = 4;
const HS_ENCRYPTED_EXTENSIONS: u8 = 8;
const HS_CERTIFICATE: u8 = 11;
const HS_SERVER_KEY_EXCHANGE: u8 = 12;
const HS_SERVER_HELLO_DONE: u8 = 14;
const HS_CERTIFICATE_VERIFY: u8 = 15;
const HS_CLIENT_KEY_EXCHANGE: u8 = 16;
const HS_FINISHED: u8 = 20;
const HS_KEY_UPDATE: u8 = 24;
const HS_COMPRESSED_CERTIFICATE: u8 = 25;

/// The largest plaintext of one record.
const MAX_PLAINTEXT: usize = 1 << 14;
/// The largest record on the wire: TLS 1.2's allowance for its expansion (TLS 1.3's is 256).
const MAX_RECORD: usize = MAX_PLAINTEXT + 2048;
/// The largest handshake message taken: certificate chains are a few KiB.
const MAX_HANDSHAKE_MESSAGE: usize = 256 << 10;
/// Records sent under one TLS 1.3 key before it is updated.
const KEY_UPDATE_AFTER: u64 = 1 << 24;
/// The random of a HelloRetryRequest (SHA-256 of "HelloRetryRequest").
const HRR_RANDOM: [u8; 32] = [
    0xCF, 0x21, 0xAD, 0x74, 0xE5, 0x9A, 0x61, 0x11, 0xBE, 0x1D, 0x8C, 0x02, 0x1E, 0x65, 0xB8, 0x91, 0xC2, 0xA2, 0x11, 0x16, 0x7A, 0xBB, 0x8C, 0x5E, 0x07, 0x9E, 0x09, 0xE2, 0xC8, 0xA8, 0x33, 0x9C,
];
/// The end of a TLS 1.3 server's random when it negotiates TLS 1.2 (RFC 8446 4.1.3).
const DOWNGRADE_TLS12: [u8; 8] = *b"DOWNGRD\x01";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsError {
    /// A message or record that is not allowed where it came.
    UnexpectedMessage,
    /// A record that does not decrypt: damaged or forged.
    BadRecordMac,
    RecordOverflow,
    /// No common version, suite or group, or a feature this side does not have.
    HandshakeFailure,
    BadCertificate,
    UnsupportedCertificate,
    CertificateExpired,
    CertificateNotYetValid,
    UnknownCa,
    HostnameMismatch,
    IllegalParameter,
    DecodeError,
    /// A Finished or a signature that does not verify.
    DecryptError,
    ProtocolVersion,
    InternalError,
    /// The peer ended the connection with this alert.
    PeerAlert(u8),
    /// Application data before the handshake is done.
    NotReady,
    /// The connection was closed (close_notify sent) or failed before.
    Closed,
    /// A record counter would wrap.
    SequenceExhausted,
}

impl TlsError {
    /// The alert this side sends for the error, if any.
    fn alert(self) -> Option<u8> {
        Some(match self {
            TlsError::UnexpectedMessage => 10,
            TlsError::BadRecordMac => 20,
            TlsError::RecordOverflow => 22,
            TlsError::HandshakeFailure => 40,
            TlsError::BadCertificate | TlsError::CertificateNotYetValid | TlsError::HostnameMismatch => 42,
            TlsError::UnsupportedCertificate => 43,
            TlsError::CertificateExpired => 45,
            TlsError::UnknownCa => 48,
            TlsError::IllegalParameter => 47,
            TlsError::DecodeError => 50,
            TlsError::DecryptError => 51,
            TlsError::ProtocolVersion => 70,
            TlsError::InternalError | TlsError::SequenceExhausted => 80,
            TlsError::PeerAlert(_) | TlsError::NotReady | TlsError::Closed => return None,
        })
    }
}

impl std::fmt::Display for TlsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TlsError::PeerAlert(code) => write!(f, "the peer sent alert {code}"),
            other => write!(f, "{other:?}"),
        }
    }
}

impl std::error::Error for TlsError {}

impl From<TlsError> for std::io::Error {
    fn from(e: TlsError) -> Self {
        std::io::Error::new(std::io::ErrorKind::InvalidData, e)
    }
}

#[derive(Clone)]
pub struct TlsServerConfig {
    /// The P-256 key, X9.63: `04 || X || Y || d`.
    pub key_x963: [u8; 97],
    /// The leaf certificate (DER) for that key.
    pub cert_der: Vec<u8>,
}

#[derive(Clone)]
pub enum TlsVerifyMode {
    /// Standard WebPKI verification against `RootStore` + UTC clock + SNI hostname.
    WebPki { roots: Arc<RootStore>, now_utc_secs: Option<u64> },
    /// Pin exact leaf certificate SHA-256 (existing tests / OTA / local peers).
    PinnedSha256([u8; 32]),
    /// Explicit opt-in skip (only for diagnostics / `connect_capture`).
    InsecureSkipVerify,
}

#[derive(Clone)]
pub struct TlsClientConfig {
    /// Sent as SNI (and verified against SAN in `TlsVerifyMode::WebPki`).
    pub server_name: Option<String>,
    /// Server certificate verification policy.
    pub verify: TlsVerifyMode,
    /// Optional ALPN protocol identifiers (e.g. `vec![b"http/1.1".to_vec()]`).
    pub alpn: Vec<Vec<u8>>,
    pub hello_profile: TlsHelloProfile,
    pub cert_compress_algs: Vec<u16>,
    pub cert_decompressor: Option<CertDecompressor>,
}

impl Default for TlsClientConfig {
    fn default() -> Self {
        Self::new(None, TlsVerifyMode::WebPki { roots: mozilla_roots(), now_utc_secs: None })
    }
}

impl TlsClientConfig {
    fn new(server_name: Option<String>, verify: TlsVerifyMode) -> Self {
        Self {
            server_name, verify, alpn: Vec::new(), hello_profile: TlsHelloProfile::Safari,
            cert_compress_algs: Vec::new(), cert_decompressor: None,
        }
    }

    /// Standard WebPKI verification with embedded roots and the system UTC clock.
    pub fn webpki(host: impl Into<String>) -> Self {
        Self { server_name: Some(host.into()), ..Self::default() }
    }

    /// Pin-verified client config (checks exact leaf SHA-256 and CertificateVerify).
    pub fn pinned(server_name: Option<String>, sha256: [u8; 32]) -> Self {
        Self::new(server_name, TlsVerifyMode::PinnedSha256(sha256))
    }

    /// Explicit opt-in unverified mode for certificate capture / diagnostics.
    pub fn insecure(server_name: Option<String>) -> Self {
        Self::new(server_name, TlsVerifyMode::InsecureSkipVerify)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NegotiatedVersion {
    Tls13,
    Tls12Compat,
}

// ---------------------------------------------------------------------------------------------
// Encoding
// ---------------------------------------------------------------------------------------------

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], TlsError> {
        if self.0.len() < n {
            return Err(TlsError::DecodeError);
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }
    fn u8(&mut self) -> Result<u8, TlsError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, TlsError> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
    fn u24(&mut self) -> Result<usize, TlsError> {
        let b = self.take(3)?;
        Ok((b[0] as usize) << 16 | (b[1] as usize) << 8 | b[2] as usize)
    }
    fn vec8(&mut self) -> Result<&'a [u8], TlsError> {
        let n = self.u8()? as usize;
        self.take(n)
    }
    fn vec16(&mut self) -> Result<&'a [u8], TlsError> {
        let n = self.u16()? as usize;
        self.take(n)
    }
    fn vec24(&mut self) -> Result<&'a [u8], TlsError> {
        let n = self.u24()?;
        self.take(n)
    }
    fn done(&self) -> bool {
        self.0.is_empty()
    }
    fn end(&self) -> Result<(), TlsError> {
        if self.done() {
            Ok(())
        } else {
            Err(TlsError::DecodeError)
        }
    }
}

fn u16_list(bytes: &[u8]) -> Result<Vec<u16>, TlsError> {
    if bytes.len() % 2 != 0 {
        return Err(TlsError::DecodeError);
    }
    Ok(bytes.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect())
}

/// Appends `width` length bytes, then what `body` writes, then fills in its length.
fn prefixed(out: &mut Vec<u8>, width: usize, body: impl FnOnce(&mut Vec<u8>)) {
    let at = out.len();
    out.resize(at + width, 0);
    body(out);
    let len = out.len() - at - width;
    for i in 0..width {
        out[at + i] = (len >> (8 * (width - 1 - i))) as u8;
    }
}

fn extension(out: &mut Vec<u8>, kind: u16, body: impl FnOnce(&mut Vec<u8>)) {
    out.extend_from_slice(&kind.to_be_bytes());
    prefixed(out, 2, body);
}

/// A handshake message: type, 24-bit length, body.
fn handshake(kind: u8, body: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut msg = vec![kind];
    prefixed(&mut msg, 3, body);
    msg
}

fn plain_record(out: &mut Vec<u8>, kind: u8, version: u16, payload: &[u8]) {
    for chunk in payload.chunks(MAX_PLAINTEXT) {
        out.push(kind);
        out.extend_from_slice(&version.to_be_bytes());
        out.extend_from_slice(&(chunk.len() as u16).to_be_bytes());
        out.extend_from_slice(chunk);
    }
}

// ---------------------------------------------------------------------------------------------
// Key schedules
// ---------------------------------------------------------------------------------------------

/// TLS 1.2's PRF with SHA-256 (RFC 5246 5).
fn prf12(secret: &[u8], label: &[u8], seed: &[u8], out: &mut [u8]) {
    let mut a = crypto::hmac_sha256(secret, &[label, seed]);
    for chunk in out.chunks_mut(32) {
        let block = crypto::hmac_sha256(secret, &[&a, label, seed]);
        chunk.copy_from_slice(&block[..chunk.len()]);
        a = crypto::hmac_sha256(secret, &[&a]);
    }
}

/// The protection of one direction's records.
enum Protect {
    /// TLS 1.3: the nonce is the IV xor the record number; the content type is inside.
    Tls13 { aead: RecordAead, iv: [u8; 12], seq: u64 },
    /// TLS 1.2 GCM: a 4-byte salt, the record number sent as the explicit nonce.
    Tls12 { gcm: Aes128Gcm, salt: [u8; 4], seq: u64 },
}

impl Protect {
    fn tls13(suite: TlsCipherSuite, secret: &HashBuf) -> Protect {
        let (aead, iv) = RecordAead::from_secret(suite, secret);
        Protect::Tls13 { aead, iv, seq: 0 }
    }

    fn seq(&self) -> u64 {
        match self {
            Protect::Tls13 { seq, .. } | Protect::Tls12 { seq, .. } => *seq,
        }
    }

    fn next_seq(&mut self) -> Result<u64, TlsError> {
        let (Protect::Tls13 { seq, .. } | Protect::Tls12 { seq, .. }) = self;
        let now = *seq;
        *seq = now.checked_add(1).ok_or(TlsError::SequenceExhausted)?;
        Ok(now)
    }

    /// Appends one protected record of `kind` holding `plain` (at most `MAX_PLAINTEXT`).
    fn seal(&mut self, kind: u8, plain: &[u8], out: &mut Vec<u8>) -> Result<(), TlsError> {
        let seq = self.next_seq()?;
        match self {
            Protect::Tls13 { aead, iv, .. } => {
                let mut nonce = *iv;
                for (n, s) in nonce[4..].iter_mut().zip(seq.to_be_bytes()) {
                    *n ^= s;
                }
                let mut inner = Vec::with_capacity(plain.len() + 1);
                inner.extend_from_slice(plain);
                inner.push(kind);
                let header = [CT_APPLICATION_DATA, 3, 3, ((inner.len() + 16) >> 8) as u8, (inner.len() + 16) as u8];
                out.extend_from_slice(&header);
                aead.seal(&nonce, &header, &inner, out);
            }
            Protect::Tls12 { gcm, salt, .. } => {
                let mut nonce = [0u8; 12];
                nonce[..4].copy_from_slice(salt);
                nonce[4..].copy_from_slice(&seq.to_be_bytes());
                let mut aad = [0u8; 13];
                aad[..8].copy_from_slice(&seq.to_be_bytes());
                aad[8] = kind;
                aad[9..11].copy_from_slice(&[3, 3]);
                aad[11..].copy_from_slice(&(plain.len() as u16).to_be_bytes());
                let len = 8 + plain.len() + 16;
                out.extend_from_slice(&[kind, 3, 3, (len >> 8) as u8, len as u8]);
                out.extend_from_slice(&seq.to_be_bytes());
                gcm.seal(&nonce, &aad, plain, out);
            }
        }
        Ok(())
    }

    /// The content type and plaintext of the record (`header` and `payload` as received).
    fn open(&mut self, header: &[u8; 5], payload: &[u8]) -> Result<(u8, Vec<u8>), TlsError> {
        let seq = self.next_seq()?;
        let mut plain = Vec::with_capacity(payload.len());
        match self {
            Protect::Tls13 { aead, iv, .. } => {
                if header[0] != CT_APPLICATION_DATA {
                    return Err(TlsError::UnexpectedMessage);
                }
                let mut nonce = *iv;
                for (n, s) in nonce[4..].iter_mut().zip(seq.to_be_bytes()) {
                    *n ^= s;
                }
                if !aead.open(&nonce, header, payload, &mut plain) {
                    return Err(TlsError::BadRecordMac);
                }
                // The content type is the last byte that is not padding.
                let end = plain.iter().rposition(|&b| b != 0).ok_or(TlsError::UnexpectedMessage)?;
                let kind = plain[end];
                plain.truncate(end);
                if plain.len() > MAX_PLAINTEXT {
                    return Err(TlsError::RecordOverflow);
                }
                Ok((kind, plain))
            }
            Protect::Tls12 { gcm, salt, .. } => {
                if payload.len() < 8 + 16 {
                    return Err(TlsError::BadRecordMac);
                }
                if payload.len() - 24 > MAX_PLAINTEXT {
                    return Err(TlsError::RecordOverflow);
                }
                let mut nonce = [0u8; 12];
                nonce[..4].copy_from_slice(salt);
                nonce[4..].copy_from_slice(&payload[..8]);
                let mut aad = [0u8; 13];
                aad[..8].copy_from_slice(&seq.to_be_bytes());
                aad[8] = header[0];
                aad[9..11].copy_from_slice(&[3, 3]);
                aad[11..].copy_from_slice(&((payload.len() - 24) as u16).to_be_bytes());
                if !gcm.open(&nonce, &aad, &payload[8..], &mut plain) {
                    return Err(TlsError::BadRecordMac);
                }
                Ok((header[0], plain))
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The connection
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    ClientWaitServerHello,
    ClientWaitEncryptedExtensions,
    ClientWaitCertificate,
    ClientWaitCertificateVerify,
    ClientWaitFinished,
    ServerWaitClientHello,
    ServerWaitFinished,
    Server12WaitClientKeyExchange,
    Server12WaitChangeCipherSpec,
    Server12WaitFinished,
    Connected,
    Failed(TlsError),
}

/// A client's offer, as a server reads it.
struct ClientHello {
    legacy_version: u16,
    random: [u8; 32],
    session_id: Vec<u8>,
    suites: Vec<u16>,
    versions: Vec<u16>,
    groups: Vec<u16>,
    shares: Vec<(u16, Vec<u8>)>,
    sig_algs: Vec<u16>,
    ems: bool,
    renegotiation: bool,
    point_formats: bool,
    /// The ALPN protocols offered, in the client's order.
    alpn: Vec<Vec<u8>>,
}

pub struct TlsConn {
    is_client: bool,
    state: State,
    version: Option<NegotiatedVersion>,
    suite: TlsCipherSuite,
    /// Wire bytes not yet a whole record.
    rx: Vec<u8>,
    /// Wire bytes to send.
    tx: Vec<u8>,
    /// Handshake bytes not yet a whole message.
    hs_buf: Vec<u8>,
    app_in: VecDeque<u8>,
    transcript: TranscriptHash,
    read: Option<Protect>,
    write: Option<Protect>,
    read_secret: HashBuf,
    write_secret: HashBuf,
    /// The handshake secret, the handshake traffic secrets (client, server) and the
    /// application ones, until used.
    hs_secret: HashBuf,
    hs_secrets: (HashBuf, HashBuf),
    ap_secrets: (HashBuf, HashBuf),
    random: [u8; 32],
    peer_random: [u8; 32],
    session_id: Vec<u8>,
    eph_x25519: [u8; 32],
    eph_p256: [u8; 32],
    eph_p384: [u8; 48],
    /// The group of the key share this side sent (client) or chose (server).
    group: u16,
    client_cfg: TlsClientConfig,
    server_cfg: Option<TlsServerConfig>,
    peer_chain: Vec<Vec<u8>>,
    negotiated_alpn: Option<Vec<u8>>,
    /// A server's ALPN protocols, in its order of preference.
    server_alpn: Vec<Vec<u8>>,
    peer_closed: bool,
    write_closed: bool,
    /// TLS 1.2: whether the extended master secret was agreed, the master secret, and the
    /// keys that take effect at each side's ChangeCipherSpec.
    ems12: bool,
    master12: [u8; 48],
    pending_read12: Option<Protect>,
    pending_write12: Option<Protect>,
    /// Whether a HelloRetryRequest was part of this handshake.
    pub(crate) retried: bool,
    /// Test hook: the group a server prefers over X25519 (makes an X25519-first client retry).
    pub(crate) prefer_group: Option<u16>,
    /// Test hook: force the server arm to pick a specific TLS 1.3 cipher suite.
    pub(crate) prefer_suite: Option<TlsCipherSuite>,
    /// Records sent under one key before a TLS 1.3 KeyUpdate.
    pub(crate) key_update_after: u64,
}

impl TlsConn {
    fn new(is_client: bool, random32: [u8; 32], eph_x25519: [u8; 32], eph_p256: [u8; 32]) -> TlsConn {
        // An ephemeral P-256 secret outside [1, n - 1] (about 2^-32 of them) is hashed until
        // it is one.
        let mut seed = eph_p256;
        let eph_p256 = crypto::p256_secret_from(|d| {
            *d = seed;
            seed = crypto::sha256(&seed);
        });
        // The P-384 secret comes from the P-256 one, domain-separated: only one of them is used
        // in a handshake, and its 256 bits exceed P-384's 192-bit security level.
        let mut eph_p384 = crate::hash_ext::sha384(&[&b"mkp-p384-eph"[..], &eph_p256[..]].concat());
        while crate::p384::p384_public_from_secret(&eph_p384).is_none() {
            eph_p384 = crate::hash_ext::sha384(&eph_p384);
        }
        let z = HashBuf::zero(32);
        TlsConn {
            is_client,
            state: if is_client { State::ClientWaitServerHello } else { State::ServerWaitClientHello },
            version: None,
            suite: TlsCipherSuite::Aes128GcmSha256,
            rx: Vec::new(),
            tx: Vec::new(),
            hs_buf: Vec::new(),
            app_in: VecDeque::new(),
            transcript: TranscriptHash::new(),
            read: None,
            write: None,
            read_secret: z,
            write_secret: z,
            hs_secret: z,
            hs_secrets: (z, z),
            ap_secrets: (z, z),
            random: random32,
            peer_random: [0; 32],
            session_id: Vec::new(),
            eph_x25519,
            eph_p256,
            eph_p384,
            group: GROUP_X25519,
            client_cfg: TlsClientConfig::default(),
            server_cfg: None,
            peer_chain: Vec::new(),
            negotiated_alpn: None,
            server_alpn: Vec::new(),
            peer_closed: false,
            write_closed: false,
            ems12: false,
            master12: [0; 48],
            pending_read12: None,
            pending_write12: None,
            retried: false,
            prefer_group: None,
            prefer_suite: None,
            key_update_after: KEY_UPDATE_AFTER,
        }
    }

    /// A client; its ClientHello is ready in `take_wire` at once.
    pub fn new_client(cfg: TlsClientConfig, random32: [u8; 32], eph_x25519: [u8; 32], eph_p256: [u8; 32]) -> Result<Self, TlsError> {
        if cfg.cert_decompressor.is_some() && cfg.cert_compress_algs.len() > 127 {
            return Err(TlsError::IllegalParameter);
        }
        let mut conn = TlsConn::new(true, random32, eph_x25519, eph_p256);
        conn.client_cfg = cfg;
        // A session id makes middleboxes take the TLS 1.3 handshake for a 1.2 resumption.
        conn.session_id = crypto::sha256(&random32).to_vec();
        let hello = conn.client_hello(GROUP_X25519, None);
        conn.transcript.update(&hello);
        plain_record(&mut conn.tx, CT_HANDSHAKE, 0x0301, &hello);
        Ok(conn)
    }

    /// A server, waiting for a ClientHello.
    pub fn new_server(cfg: TlsServerConfig, random32: [u8; 32], eph_x25519: [u8; 32], eph_p256: [u8; 32]) -> Result<Self, TlsError> {
        if crypto::p256_public_from_secret(cfg.key_x963[65..].try_into().unwrap()).as_ref().map(|p| &p[..]) != Some(&cfg.key_x963[..65]) {
            return Err(TlsError::InternalError);
        }
        let mut conn = TlsConn::new(false, random32, eph_x25519, eph_p256);
        conn.server_cfg = Some(cfg);
        Ok(conn)
    }

    /// A server's ALPN protocols, most preferred first (RFC 7301): the first one the client also
    /// offers is chosen. Set before the ClientHello arrives.
    pub fn set_server_alpn(&mut self, protocols: &[&[u8]]) {
        self.server_alpn = protocols.iter().map(|p| p.to_vec()).collect();
    }

    pub fn handshake_done(&self) -> bool {
        self.state == State::Connected
    }

    pub fn version(&self) -> Option<NegotiatedVersion> {
        self.version.filter(|_| self.handshake_done())
    }

    /// Negotiated TLS 1.3 cipher suite (if TLS 1.3 completed).
    pub fn cipher_suite(&self) -> Option<TlsCipherSuite> {
        (self.handshake_done() && self.version == Some(NegotiatedVersion::Tls13)).then_some(self.suite)
    }

    /// Negotiated ALPN protocol identifier, if any.
    pub fn negotiated_alpn(&self) -> Option<&[u8]> {
        self.negotiated_alpn.as_deref()
    }

    /// The server's leaf certificate, as a client received it.
    pub fn peer_cert_der(&self) -> Option<&[u8]> {
        self.peer_chain.first().map(|v| v.as_slice())
    }

    /// The server's full certificate chain (leaf first), as received in TLS `Certificate`.
    pub fn peer_cert_chain_der(&self) -> &[Vec<u8>] {
        &self.peer_chain
    }

    /// Plaintext bytes already decrypted and buffered for reading.
    pub fn buffered_app_len(&self) -> usize {
        self.app_in.len()
    }

    /// Whether the peer sent close_notify: no more application data comes.
    pub fn peer_closed(&self) -> bool {
        self.peer_closed
    }

    /// Moves the bytes waiting for the wire to `out`.
    pub fn take_wire(&mut self, out: &mut Vec<u8>) {
        out.append(&mut self.tx);
    }

    /// Takes bytes from the wire: records are processed as they complete. An error ends the
    /// connection (its alert is in `take_wire`).
    pub fn feed_wire(&mut self, bytes: &[u8]) -> Result<(), TlsError> {
        if let State::Failed(e) = self.state {
            return Err(e);
        }
        self.rx.extend_from_slice(bytes);
        let mut at = 0;
        let result = loop {
            let rest = &self.rx[at..];
            if rest.len() < 5 {
                break Ok(());
            }
            let len = u16::from_be_bytes([rest[3], rest[4]]) as usize;
            if len > MAX_RECORD {
                break Err(TlsError::RecordOverflow);
            }
            if rest.len() < 5 + len {
                break Ok(());
            }
            let header: [u8; 5] = rest[..5].try_into().unwrap();
            let payload = rest[5..5 + len].to_vec();
            at += 5 + len;
            if let Err(e) = self.on_record(&header, &payload) {
                break Err(e);
            }
        };
        self.rx.drain(..at);
        result.map_err(|e| self.fail(e))
    }

    /// Ends the connection for `e`: the alert goes out (protected when keys are in place).
    fn fail(&mut self, e: TlsError) -> TlsError {
        if let Some(alert) = e.alert() {
            self.send_alert(2, alert);
        }
        self.state = State::Failed(e);
        e
    }

    fn send_alert(&mut self, level: u8, description: u8) {
        let body = [level, description];
        match self.write.as_mut() {
            Some(write) => {
                let _ = write.seal(CT_ALERT, &body, &mut self.tx);
            }
            None => plain_record(&mut self.tx, CT_ALERT, 0x0303, &body),
        }
    }

    /// Sends handshake bytes: protected once there are keys.
    fn send_handshake(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        match self.write.as_mut() {
            Some(write) => {
                for chunk in msg.chunks(MAX_PLAINTEXT) {
                    write.seal(CT_HANDSHAKE, chunk, &mut self.tx)?;
                }
            }
            None => plain_record(&mut self.tx, CT_HANDSHAKE, 0x0303, msg),
        }
        Ok(())
    }

    fn on_record(&mut self, header: &[u8; 5], payload: &[u8]) -> Result<(), TlsError> {
        if header[0] == CT_CHANGE_CIPHER_SPEC {
            if payload != [1] {
                return Err(TlsError::UnexpectedMessage);
            }
            return match self.state {
                State::Server12WaitChangeCipherSpec => {
                    self.read = Some(self.pending_read12.take().ok_or(TlsError::InternalError)?);
                    if !self.hs_buf.is_empty() {
                        return Err(TlsError::UnexpectedMessage);
                    }
                    self.state = State::Server12WaitFinished;
                    Ok(())
                }
                // TLS 1.3's middlebox compatibility: ignored during the handshake.
                State::Connected | State::Failed(_) => Err(TlsError::UnexpectedMessage),
                _ if self.version != Some(NegotiatedVersion::Tls12Compat) => Ok(()),
                _ => Err(TlsError::UnexpectedMessage),
            };
        }
        let (kind, plain) = match self.read.as_mut() {
            Some(read) => read.open(header, payload)?,
            None => {
                if payload.len() > MAX_PLAINTEXT {
                    return Err(TlsError::RecordOverflow);
                }
                (header[0], payload.to_vec())
            }
        };
        match kind {
            CT_ALERT => {
                if plain.len() != 2 {
                    return Err(TlsError::DecodeError);
                }
                match plain[1] {
                    0 => {
                        self.peer_closed = true;
                        Ok(())
                    }
                    90 if plain[0] == 1 => Ok(()), // user_canceled, a warning
                    code => Err(TlsError::PeerAlert(code)),
                }
            }
            CT_HANDSHAKE => {
                if plain.is_empty() {
                    return Err(TlsError::UnexpectedMessage);
                }
                self.hs_buf.extend_from_slice(&plain);
                while self.hs_buf.len() >= 4 {
                    let len = (self.hs_buf[1] as usize) << 16 | (self.hs_buf[2] as usize) << 8 | self.hs_buf[3] as usize;
                    if len > MAX_HANDSHAKE_MESSAGE {
                        return Err(TlsError::DecodeError);
                    }
                    if self.hs_buf.len() < 4 + len {
                        break;
                    }
                    let msg: Vec<u8> = self.hs_buf.drain(..4 + len).collect();
                    self.on_handshake(&msg)?;
                }
                Ok(())
            }
            CT_APPLICATION_DATA => {
                if self.state != State::Connected || self.read.is_none() {
                    return Err(TlsError::UnexpectedMessage);
                }
                self.app_in.extend(plain);
                Ok(())
            }
            _ => Err(TlsError::UnexpectedMessage),
        }
    }

    /// A key change must fall on a record boundary: no handshake bytes may be left over.
    fn key_change_aligned(&self) -> Result<(), TlsError> {
        if self.hs_buf.is_empty() {
            Ok(())
        } else {
            Err(TlsError::UnexpectedMessage)
        }
    }

    fn on_handshake(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        let kind = msg[0];
        let body = &msg[4..];
        match (self.state, kind) {
            (State::ClientWaitServerHello, HS_SERVER_HELLO) => self.client_on_server_hello(msg),
            (State::ClientWaitEncryptedExtensions, HS_ENCRYPTED_EXTENSIONS) => {
                let mut r = Reader(body);
                let mut exts = Reader(r.vec16()?);
                r.end()?;
                while !exts.done() {
                    let ext_kind = exts.u16()?;
                    let mut ed = Reader(exts.vec16()?);
                    if ext_kind == EXT_ALPN {
                        let mut plist = Reader(ed.vec16()?);
                        let proto = plist.vec8()?;
                        plist.end()?;
                        ed.end()?;
                        if !self.client_cfg.alpn.iter().any(|p| p.as_slice() == proto) {
                            return Err(TlsError::IllegalParameter);
                        }
                        self.negotiated_alpn = Some(proto.to_vec());
                    }
                }
                self.transcript.update(msg);
                self.state = State::ClientWaitCertificate;
                Ok(())
            }
            (State::ClientWaitCertificate, HS_CERTIFICATE) => self.client_on_certificate_body(body, msg),
            (State::ClientWaitCertificate, HS_COMPRESSED_CERTIFICATE) => self.client_on_compressed_certificate(msg),
            (State::ClientWaitCertificateVerify, HS_CERTIFICATE_VERIFY) => self.client_on_certificate_verify(msg),
            (State::ClientWaitFinished, HS_FINISHED) => self.client_on_finished(msg),
            (State::ServerWaitClientHello, HS_CLIENT_HELLO) => self.server_on_client_hello(msg),
            (State::ServerWaitFinished, HS_FINISHED) => {
                let expected = self.suite.finished_mac(&self.hs_secrets.0, &self.transcript_hash());
                if !crypto::constant_time_eq(body, expected.as_slice()) {
                    return Err(TlsError::DecryptError);
                }
                self.transcript.update(msg);
                self.key_change_aligned()?;
                self.read_secret = self.ap_secrets.0;
                self.read = Some(Protect::tls13(self.suite, &self.read_secret));
                self.state = State::Connected;
                Ok(())
            }
            (State::Server12WaitClientKeyExchange, HS_CLIENT_KEY_EXCHANGE) => self.server12_on_client_key_exchange(msg),
            (State::Server12WaitFinished, HS_FINISHED) => self.server12_on_finished(msg),
            (State::Connected, HS_NEW_SESSION_TICKET) if self.is_client && self.version == Some(NegotiatedVersion::Tls13) => Ok(()),
            (State::Connected, HS_KEY_UPDATE) if self.version == Some(NegotiatedVersion::Tls13) => self.on_key_update(body),
            _ => Err(TlsError::UnexpectedMessage),
        }
    }

    fn transcript_hash(&self) -> HashBuf {
        self.transcript.current_hash()
    }

    /// The shared secret of our ephemeral key for `group` and the peer's share.
    fn key_exchange(&self, group: u16, share: &[u8]) -> Result<Vec<u8>, TlsError> {
        match group {
            GROUP_X25519 => {
                let share: &[u8; 32] = share.try_into().map_err(|_| TlsError::IllegalParameter)?;
                let shared = crypto::x25519(&self.eph_x25519, share);
                if shared == [0; 32] {
                    return Err(TlsError::IllegalParameter);
                }
                Ok(shared.to_vec())
            }
            GROUP_P256 => {
                let share: &[u8; 65] = share.try_into().map_err(|_| TlsError::IllegalParameter)?;
                Ok(crypto::p256_ecdh(&self.eph_p256, share).ok_or(TlsError::IllegalParameter)?.to_vec())
            }
            GROUP_P384 => {
                let share: &[u8; 97] = share.try_into().map_err(|_| TlsError::IllegalParameter)?;
                Ok(crate::p384::p384_ecdh(&self.eph_p384, share).ok_or(TlsError::IllegalParameter)?.to_vec())
            }
            _ => Err(TlsError::IllegalParameter),
        }
    }

    fn public_share(&self, group: u16) -> Vec<u8> {
        match group {
            GROUP_P256 => crypto::p256_public_from_secret(&self.eph_p256).expect("a valid ephemeral secret").to_vec(),
            GROUP_P384 => crate::p384::p384_public_from_secret(&self.eph_p384).expect("a valid ephemeral secret").to_vec(),
            _ => crypto::x25519_public(&self.eph_x25519).to_vec(),
        }
    }

    /// The handshake secrets from the shared secret and the transcript through ServerHello.
    fn derive_handshake_secrets(&mut self, shared: &[u8]) -> HashBuf {
        let zeros = [0u8; 48];
        let z = &zeros[..self.suite.hash_len()];
        let early = self.suite.hkdf_extract(z, z);
        let empty_hash = self.suite.empty_hash();
        let derived = self.suite.derive_secret(&early, "derived", &empty_hash);
        let hs = self.suite.hkdf_extract(derived.as_slice(), shared);
        let h = self.transcript_hash();
        self.hs_secrets = (
            self.suite.derive_secret(&hs, "c hs traffic", &h),
            self.suite.derive_secret(&hs, "s hs traffic", &h),
        );
        hs
    }

    /// The application secrets from the handshake secret and the transcript through the
    /// server's Finished.
    fn derive_application_secrets(&mut self, hs: &HashBuf) {
        let zeros = [0u8; 48];
        let z = &zeros[..self.suite.hash_len()];
        let empty_hash = self.suite.empty_hash();
        let derived = self.suite.derive_secret(hs, "derived", &empty_hash);
        let master = self.suite.hkdf_extract(derived.as_slice(), z);
        let h = self.transcript_hash();
        self.ap_secrets = (
            self.suite.derive_secret(&master, "c ap traffic", &h),
            self.suite.derive_secret(&master, "s ap traffic", &h),
        );
    }

    // --- the client --------------------------------------------------------------------------

    fn client_hello(&self, group: u16, cookie: Option<&[u8]>) -> Vec<u8> {
        hello::build_client_hello(&self.random, &self.session_id, &self.client_cfg, group, &self.public_share(group), cookie)
    }

    fn client_on_server_hello(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        let mut r = Reader(&msg[4..]);
        if r.u16()? != 0x0303 {
            return Err(TlsError::ProtocolVersion);
        }
        let random: [u8; 32] = r.take(32)?.try_into().unwrap();
        let session_id = r.vec8()?;
        let suite = r.u16()?;
        let compression = r.u8()?;
        if r.done() { return Err(TlsError::ProtocolVersion); }
        let mut exts = Reader(r.vec16()?);
        r.end()?;
        let (mut version, mut share, mut cookie) = (None, None, None);
        while !exts.done() {
            let kind = exts.u16()?;
            let mut data = Reader(exts.vec16()?);
            match kind {
                EXT_SUPPORTED_VERSIONS => version = Some(data.u16()?),
                EXT_KEY_SHARE => {
                    let group = data.u16()?;
                    share = Some((group, if data.done() { None } else { Some(data.vec16()?.to_vec()) }));
                }
                EXT_COOKIE => cookie = Some(data.vec16()?.to_vec()),
                _ => {}
            }
        }
        if version != Some(0x0304) {
            return Err(TlsError::ProtocolVersion);
        }
        let chosen_suite = TlsCipherSuite::from_u16(suite).ok_or(TlsError::IllegalParameter)?;
        if compression != 0 || session_id != self.session_id.as_slice() {
            return Err(TlsError::IllegalParameter);
        }
        if self.retried && chosen_suite != self.suite {
            return Err(TlsError::IllegalParameter);
        }
        self.suite = chosen_suite;
        if random == HRR_RANDOM {
            // A HelloRetryRequest: the server wants a share for another group.
            let Some((group, None)) = share else { return Err(TlsError::IllegalParameter) };
            if self.retried || group == self.group || !matches!(group, GROUP_X25519 | GROUP_P256 | GROUP_P384) {
                return Err(TlsError::IllegalParameter);
            }
            self.retried = true;
            self.group = group;
            self.transcript.reset_for_hrr(chosen_suite);
            self.transcript.update(msg);
            let hello = self.client_hello(group, cookie.as_deref());
            self.transcript.update(&hello);
            plain_record(&mut self.tx, CT_HANDSHAKE, 0x0303, &hello);
            return Ok(());
        }
        let Some((group, Some(key))) = share else { return Err(TlsError::IllegalParameter) };
        if group != self.group {
            return Err(TlsError::IllegalParameter);
        }
        self.transcript.select_suite(chosen_suite);
        self.peer_random = random;
        self.transcript.update(msg);
        let shared = self.key_exchange(group, &key)?;
        self.hs_secret = self.derive_handshake_secrets(&shared);
        self.key_change_aligned()?;
        self.read = Some(Protect::tls13(self.suite, &self.hs_secrets.1));
        // RFC 8446 §6: from here an alert (a certificate this client refuses) goes out under the
        // client handshake key, which the server now reads with.
        self.write = Some(Protect::tls13(self.suite, &self.hs_secrets.0));
        self.version = Some(NegotiatedVersion::Tls13);
        self.state = State::ClientWaitEncryptedExtensions;
        Ok(())
    }

    fn client_on_compressed_certificate(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        let body = decompress_certificate(&msg[4..], &self.client_cfg, MAX_HANDSHAKE_MESSAGE)?;
        self.client_on_certificate_body(&body, msg)
    }

    fn client_on_certificate_body(&mut self, body: &[u8], transcript_msg: &[u8]) -> Result<(), TlsError> {
        let chain = hello::parse_certificate_chain(body)?;
        tls13_verify::verify_server_chain(&chain, &self.client_cfg)?;
        self.peer_chain = chain;
        self.transcript.update(transcript_msg);
        self.state = State::ClientWaitCertificateVerify;
        Ok(())
    }

    fn client_on_certificate_verify(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        let mut r = Reader(&msg[4..]);
        let scheme = r.u16()?;
        let sig = r.vec16()?;
        r.end()?;
        let leaf_der = self.peer_chain.first().ok_or(TlsError::InternalError)?;
        let leaf = x509::parse_cert(leaf_der).map_err(|_| TlsError::BadCertificate)?;
        tls13_verify::verify_certificate_verify(&leaf.pub_key, scheme, self.transcript_hash().as_slice(), sig)?;
        self.transcript.update(msg);
        self.state = State::ClientWaitFinished;
        Ok(())
    }

    fn client_on_finished(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        let expected = self.suite.finished_mac(&self.hs_secrets.1, &self.transcript_hash());
        if !crypto::constant_time_eq(&msg[4..], expected.as_slice()) {
            return Err(TlsError::DecryptError);
        }
        self.transcript.update(msg);
        let hs = self.hs_secret;
        self.derive_application_secrets(&hs);
        let verify = self.suite.finished_mac(&self.hs_secrets.0, &self.transcript_hash());
        let fin = handshake(HS_FINISHED, |m| m.extend_from_slice(verify.as_slice()));
        self.transcript.update(&fin);
        // The compatibility ChangeCipherSpec, then the Finished under the handshake key.
        plain_record(&mut self.tx, CT_CHANGE_CIPHER_SPEC, 0x0303, &[1]);
        self.send_handshake(&fin)?;
        self.key_change_aligned()?;
        self.write_secret = self.ap_secrets.0;
        self.read_secret = self.ap_secrets.1;
        self.write = Some(Protect::tls13(self.suite, &self.write_secret));
        self.read = Some(Protect::tls13(self.suite, &self.read_secret));
        self.state = State::Connected;
        Ok(())
    }

    // --- the server --------------------------------------------------------------------------

    fn parse_client_hello(body: &[u8]) -> Result<ClientHello, TlsError> {
        let mut r = Reader(body);
        let legacy_version = r.u16()?;
        let random: [u8; 32] = r.take(32)?.try_into().unwrap();
        let session_id = r.vec8()?.to_vec();
        if session_id.len() > 32 {
            return Err(TlsError::DecodeError);
        }
        let suites = u16_list(r.vec16()?)?;
        let compression = r.vec8()?;
        if !compression.contains(&0) {
            return Err(TlsError::IllegalParameter);
        }
        let mut hello = ClientHello { legacy_version, random, session_id, suites, versions: Vec::new(), groups: Vec::new(), shares: Vec::new(), sig_algs: Vec::new(), ems: false, renegotiation: false, point_formats: false, alpn: Vec::new() };
        hello.renegotiation = hello.suites.contains(&SCSV_RENEGOTIATION);
        if r.done() {
            return Ok(hello);
        }
        let mut exts = Reader(r.vec16()?);
        r.end()?;
        while !exts.done() {
            let kind = exts.u16()?;
            let data = exts.vec16()?;
            let mut d = Reader(data);
            match kind {
                EXT_SUPPORTED_VERSIONS => hello.versions = u16_list(d.vec8()?)?,
                EXT_SUPPORTED_GROUPS => hello.groups = u16_list(d.vec16()?)?,
                EXT_SIGNATURE_ALGORITHMS => hello.sig_algs = u16_list(d.vec16()?)?,
                EXT_KEY_SHARE => {
                    let mut list = Reader(d.vec16()?);
                    while !list.done() {
                        let group = list.u16()?;
                        hello.shares.push((group, list.vec16()?.to_vec()));
                    }
                }
                EXT_EXTENDED_MASTER_SECRET => hello.ems = true,
                EXT_RENEGOTIATION_INFO => {
                    if d.vec8()?.is_empty() {
                        hello.renegotiation = true;
                    } else {
                        return Err(TlsError::HandshakeFailure);
                    }
                }
                EXT_EC_POINT_FORMATS => hello.point_formats = true,
                EXT_ALPN => {
                    let mut list = Reader(d.vec16()?);
                    while !list.done() {
                        hello.alpn.push(list.vec8()?.to_vec());
                    }
                }
                _ => {}
            }
        }
        Ok(hello)
    }

    fn server_on_client_hello(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        let hello = TlsConn::parse_client_hello(&msg[4..])?;
        if hello.versions.contains(&0x0304) {
            let suite = if let Some(pref) = self.prefer_suite {
                hello.suites.contains(&(pref as u16)).then_some(pref)
            } else {
                [TlsCipherSuite::Aes128GcmSha256, TlsCipherSuite::Aes256GcmSha384, TlsCipherSuite::ChaCha20Poly1305Sha256]
                    .into_iter()
                    .find(|&s| hello.suites.contains(&(s as u16)))
            };
            if let Some(suite) = suite {
                return self.server13_on_client_hello(msg, hello, suite);
            }
        }
        if self.retried {
            return Err(TlsError::IllegalParameter); // the second hello must offer what the first did
        }
        if hello.legacy_version >= 0x0303 && hello.suites.contains(&TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256) {
            return self.server12_on_client_hello(msg, hello);
        }
        Err(if hello.versions.is_empty() && hello.legacy_version < 0x0303 { TlsError::ProtocolVersion } else { TlsError::HandshakeFailure })
    }

    fn server13_on_client_hello(&mut self, msg: &[u8], hello: ClientHello, suite: TlsCipherSuite) -> Result<(), TlsError> {
        if !hello.sig_algs.contains(&SIG_ECDSA_P256_SHA256) {
            return Err(TlsError::HandshakeFailure);
        }
        if self.retried && suite != self.suite {
            return Err(TlsError::IllegalParameter);
        }
        self.suite = suite;
        let preference = self.prefer_group.into_iter().chain([GROUP_X25519, GROUP_P256, GROUP_P384]);
        let group = preference.into_iter().find(|g| hello.groups.contains(g)).ok_or(TlsError::HandshakeFailure)?;
        let share = hello.shares.iter().find(|(g, _)| *g == group).map(|(_, key)| key.clone());
        let Some(share) = share else {
            if self.retried {
                return Err(TlsError::IllegalParameter);
            }
            // HelloRetryRequest: ask for a share of the group this server picked.
            self.retried = true;
            self.group = group;
            self.transcript.update(msg);
            self.transcript.reset_for_hrr(suite);
            let hrr = self.server_hello(&HRR_RANDOM, &hello.session_id, |m| m.extend_from_slice(&group.to_be_bytes()));
            self.transcript.update(&hrr);
            plain_record(&mut self.tx, CT_HANDSHAKE, 0x0303, &hrr);
            return Ok(());
        };
        if self.retried && group != self.group {
            return Err(TlsError::IllegalParameter);
        }
        self.transcript.select_suite(suite);
        self.group = group;
        self.peer_random = hello.random;
        self.version = Some(NegotiatedVersion::Tls13);
        self.transcript.update(msg);
        let shared = self.key_exchange(group, &share)?;
        let public = self.public_share(group);
        let random = self.random;
        let sh = self.server_hello(&random, &hello.session_id, |m| {
            m.extend_from_slice(&group.to_be_bytes());
            prefixed(m, 2, |m| m.extend_from_slice(&public));
        });
        self.transcript.update(&sh);
        plain_record(&mut self.tx, CT_HANDSHAKE, 0x0303, &sh);
        let hs = self.derive_handshake_secrets(&shared);
        self.key_change_aligned()?;
        self.write = Some(Protect::tls13(self.suite, &self.hs_secrets.1));
        self.read = Some(Protect::tls13(self.suite, &self.hs_secrets.0));

        let cfg = self.server_cfg.clone().ok_or(TlsError::InternalError)?;
        // RFC 7301 §3.2: the server's most preferred protocol the client offered.
        self.negotiated_alpn = self.server_alpn.iter().find(|p| hello.alpn.contains(p)).cloned();
        let alpn = self.negotiated_alpn.clone();
        let ee = handshake(HS_ENCRYPTED_EXTENSIONS, |m| {
            prefixed(m, 2, |m| {
                if let Some(proto) = &alpn {
                    extension(m, EXT_ALPN, |m| prefixed(m, 2, |m| prefixed(m, 1, |m| m.extend_from_slice(proto))));
                }
            })
        });
        self.transcript.update(&ee);
        let cert = handshake(HS_CERTIFICATE, |m| {
            m.push(0);
            prefixed(m, 3, |m| {
                prefixed(m, 3, |m| m.extend_from_slice(&cfg.cert_der));
                m.extend_from_slice(&[0, 0]);
            });
        });
        self.transcript.update(&cert);
        let d: &[u8; 32] = cfg.key_x963[65..].try_into().unwrap();
        let cv_content = tls13_verify::certificate_verify_content(self.transcript_hash().as_slice());
        let sig = crypto::p256_sign_rfc6979(d, &cv_content).ok_or(TlsError::InternalError)?;
        let cv = handshake(HS_CERTIFICATE_VERIFY, |m| {
            m.extend_from_slice(&SIG_ECDSA_P256_SHA256.to_be_bytes());
            prefixed(m, 2, |m| m.extend_from_slice(&crypto::ecdsa_der_from_raw(&sig)));
        });
        self.transcript.update(&cv);
        let verify = self.suite.finished_mac(&self.hs_secrets.1, &self.transcript_hash());
        let fin = handshake(HS_FINISHED, |m| m.extend_from_slice(verify.as_slice()));
        self.transcript.update(&fin);
        let flight = [ee, cert, cv, fin].concat();
        self.send_handshake(&flight)?;
        self.derive_application_secrets(&hs);
        self.write_secret = self.ap_secrets.1;
        self.write = Some(Protect::tls13(self.suite, &self.write_secret));
        self.state = State::ServerWaitFinished;
        Ok(())
    }

    fn server_hello(&self, random: &[u8; 32], session_id: &[u8], key_share: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
        handshake(HS_SERVER_HELLO, |m| {
            m.extend_from_slice(&[3, 3]);
            m.extend_from_slice(random);
            prefixed(m, 1, |m| m.extend_from_slice(session_id));
            m.extend_from_slice(&(self.suite as u16).to_be_bytes());
            m.push(0);
            prefixed(m, 2, |m| {
                extension(m, EXT_SUPPORTED_VERSIONS, |m| m.extend_from_slice(&[3, 4]));
                extension(m, EXT_KEY_SHARE, key_share);
            });
        })
    }

    fn on_key_update(&mut self, body: &[u8]) -> Result<(), TlsError> {
        let requested = match body {
            [0] => false,
            [1] => true,
            _ => return Err(TlsError::DecodeError),
        };
        self.key_change_aligned()?;
        let mut next = [0u8; 48];
        let n = self.suite.hash_len();
        self.suite.hkdf_expand_label(&self.read_secret, "traffic upd", &[], &mut next[..n]);
        self.read_secret = HashBuf::from_slice(&next[..n]);
        self.read = Some(Protect::tls13(self.suite, &self.read_secret));
        if requested && !self.write_closed {
            self.update_write_key(false)?;
        }
        Ok(())
    }

    /// Sends a KeyUpdate under the current key, then switches to the next one.
    fn update_write_key(&mut self, request_peer: bool) -> Result<(), TlsError> {
        let msg = handshake(HS_KEY_UPDATE, |m| m.push(u8::from(request_peer)));
        self.send_handshake(&msg)?;
        let mut next = [0u8; 48];
        let n = self.suite.hash_len();
        self.suite.hkdf_expand_label(&self.write_secret, "traffic upd", &[], &mut next[..n]);
        self.write_secret = HashBuf::from_slice(&next[..n]);
        self.write = Some(Protect::tls13(self.suite, &self.write_secret));
        Ok(())
    }

    /// TLS 1.3: updates this side's sending key and asks the peer to update its own.
    pub fn request_key_update(&mut self) -> Result<(), TlsError> {
        if self.state != State::Connected || self.version != Some(NegotiatedVersion::Tls13) {
            return Err(TlsError::NotReady);
        }
        self.update_write_key(true)
    }

    // --- the TLS 1.2 server arm --------------------------------------------------------------

    fn server12_on_client_hello(&mut self, msg: &[u8], hello: ClientHello) -> Result<(), TlsError> {
        let group = if hello.groups.contains(&GROUP_X25519) {
            GROUP_X25519
        } else if hello.groups.is_empty() || hello.groups.contains(&GROUP_P256) {
            GROUP_P256
        } else {
            return Err(TlsError::HandshakeFailure);
        };
        if !hello.sig_algs.is_empty() && !hello.sig_algs.contains(&SIG_ECDSA_P256_SHA256) {
            return Err(TlsError::HandshakeFailure);
        }
        self.group = group;
        self.version = Some(NegotiatedVersion::Tls12Compat);
        self.peer_random = hello.random;
        self.random[24..].copy_from_slice(&DOWNGRADE_TLS12);
        self.transcript.update(msg);
        let ems = hello.ems;
        self.ems12 = ems;
        let cfg = self.server_cfg.clone().ok_or(TlsError::InternalError)?;
        let random = self.random;
        let sh = handshake(HS_SERVER_HELLO, |m| {
            m.extend_from_slice(&[3, 3]);
            m.extend_from_slice(&random);
            m.push(0); // no session id: no resumption
            m.extend_from_slice(&TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256.to_be_bytes());
            m.push(0);
            prefixed(m, 2, |m| {
                if hello.renegotiation {
                    extension(m, EXT_RENEGOTIATION_INFO, |m| m.push(0));
                }
                if ems {
                    extension(m, EXT_EXTENDED_MASTER_SECRET, |_| {});
                }
                if hello.point_formats {
                    extension(m, EXT_EC_POINT_FORMATS, |m| m.extend_from_slice(&[1, 0]));
                }
            });
        });
        let cert = handshake(HS_CERTIFICATE, |m| prefixed(m, 3, |m| prefixed(m, 3, |m| m.extend_from_slice(&cfg.cert_der))));
        let public = self.public_share(group);
        let mut params = vec![3];
        params.extend_from_slice(&group.to_be_bytes());
        params.push(public.len() as u8);
        params.extend_from_slice(&public);
        let signed = [&self.peer_random[..], &self.random[..], &params].concat();
        let d: &[u8; 32] = cfg.key_x963[65..].try_into().unwrap();
        let sig = crypto::p256_sign_rfc6979(d, &signed).ok_or(TlsError::InternalError)?;
        let ske = handshake(HS_SERVER_KEY_EXCHANGE, |m| {
            m.extend_from_slice(&params);
            m.extend_from_slice(&SIG_ECDSA_P256_SHA256.to_be_bytes());
            prefixed(m, 2, |m| m.extend_from_slice(&crypto::ecdsa_der_from_raw(&sig)));
        });
        let done = handshake(HS_SERVER_HELLO_DONE, |_| {});
        for part in [&sh, &cert, &ske, &done] {
            self.transcript.update(part);
        }
        plain_record(&mut self.tx, CT_HANDSHAKE, 0x0303, &[sh, cert, ske, done].concat());
        self.state = State::Server12WaitClientKeyExchange;
        Ok(())
    }

    fn server12_on_client_key_exchange(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        let mut r = Reader(&msg[4..]);
        let share = r.vec8()?;
        r.end()?;
        let pms = self.key_exchange(self.group, share)?;
        self.transcript.update(msg);
        let mut master = [0u8; 48];
        if self.ems12 {
            prf12(&pms, b"extended master secret", &self.transcript.sha256_hash(), &mut master);
        } else {
            prf12(&pms, b"master secret", &[&self.peer_random[..], &self.random[..]].concat(), &mut master);
        }
        self.master12 = master;
        let mut block = [0u8; 40];
        prf12(&master, b"key expansion", &[&self.random[..], &self.peer_random[..]].concat(), &mut block);
        let key = |at: usize| -> [u8; 16] { block[at..at + 16].try_into().unwrap() };
        let salt = |at: usize| -> [u8; 4] { block[at..at + 4].try_into().unwrap() };
        let client = Protect::Tls12 { gcm: Aes128Gcm::new(&key(0)), salt: salt(32), seq: 0 };
        let server = Protect::Tls12 { gcm: Aes128Gcm::new(&key(16)), salt: salt(36), seq: 0 };
        self.pending_read12 = Some(client);
        self.pending_write12 = Some(server);
        self.state = State::Server12WaitChangeCipherSpec;
        Ok(())
    }

    fn server12_on_finished(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        let mut expected = [0u8; 12];
        prf12(&self.master12, b"client finished", &self.transcript.sha256_hash(), &mut expected);
        if !crypto::constant_time_eq(&msg[4..], &expected) {
            return Err(TlsError::DecryptError);
        }
        self.transcript.update(msg);
        let mut verify = [0u8; 12];
        prf12(&self.master12, b"server finished", &self.transcript.sha256_hash(), &mut verify);
        let write = self.pending_write12.take().ok_or(TlsError::InternalError)?;
        plain_record(&mut self.tx, CT_CHANGE_CIPHER_SPEC, 0x0303, &[1]);
        self.write = Some(write);
        self.send_handshake(&handshake(HS_FINISHED, |m| m.extend_from_slice(&verify)))?;
        self.state = State::Connected;
        Ok(())
    }

    // --- application data ----------------------------------------------------------------------

    /// Protects `plain` for the wire (in records of at most 16 KiB). Returns its length.
    pub fn write_app(&mut self, plain: &[u8]) -> Result<usize, TlsError> {
        if let State::Failed(e) = self.state {
            return Err(e);
        }
        if self.state != State::Connected {
            return Err(TlsError::NotReady);
        }
        if self.write_closed {
            return Err(TlsError::Closed);
        }
        for chunk in plain.chunks(MAX_PLAINTEXT) {
            if self.version == Some(NegotiatedVersion::Tls13) && self.write.as_ref().is_some_and(|w| w.seq() >= self.key_update_after) {
                self.update_write_key(false)?;
            }
            let write = self.write.as_mut().ok_or(TlsError::InternalError)?;
            if let Err(e) = write.seal(CT_APPLICATION_DATA, chunk, &mut self.tx) {
                return Err(self.fail(e));
            }
        }
        Ok(plain.len())
    }

    /// Copies received application data to `out`. 0: none waiting (see `peer_closed`).
    pub fn read_app(&mut self, out: &mut [u8]) -> Result<usize, TlsError> {
        let n = out.len().min(self.app_in.len());
        for (o, b) in out.iter_mut().zip(self.app_in.drain(..n)) {
            *o = b;
        }
        if n == 0 {
            if let State::Failed(e) = self.state {
                return Err(e);
            }
        }
        Ok(n)
    }

    /// Sends close_notify: this side writes no more.
    pub fn close_notify(&mut self) {
        if !self.write_closed && !matches!(self.state, State::Failed(_)) {
            self.send_alert(1, 0);
            self.write_closed = true;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// A stream
// ---------------------------------------------------------------------------------------------

/// A `TlsConn` over a byte stream: the handshake runs in the constructor; then `Read` and
/// `Write` carry application data.
///
/// Protected bytes the socket has not taken yet (a write that timed out or would block part
/// way) stay in `wire_out` from `wire_off` on and go first on the next write or flush: a record
/// is never cut short on the wire.
pub struct TlsStream<S: Read + Write> {
    conn: TlsConn,
    sock: S,
    buf: Vec<u8>,
    wire_out: Vec<u8>,
    wire_off: usize,
}

/// A write that only has to wait (the protected bytes are kept for the next try).
fn is_retry(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
}

/// Splits 96 random bytes: the hello's random, the X25519 and the P-256 ephemeral secrets.
fn split_random(random: &[u8; 96]) -> ([u8; 32], [u8; 32], [u8; 32]) {
    (random[..32].try_into().unwrap(), random[32..64].try_into().unwrap(), random[64..].try_into().unwrap())
}

impl<S: Read + Write> TlsStream<S> {
    /// Connects as a client over `sock` (96 bytes of `random` for its secrets).
    pub fn connect(sock: S, cfg: TlsClientConfig, random: &[u8; 96]) -> std::io::Result<Self> {
        let (r, x, p) = split_random(random);
        TlsStream { conn: TlsConn::new_client(cfg, r, x, p)?, sock, buf: vec![0; 1 << 14], wire_out: Vec::new(), wire_off: 0 }.handshake()
    }

    /// Accepts a client over `sock` (96 bytes of `random` for its secrets).
    pub fn accept(sock: S, cfg: TlsServerConfig, random: &[u8; 96]) -> std::io::Result<Self> {
        Self::accept_alpn(sock, cfg, random, &[])
    }

    /// `accept`, choosing from `alpn` (most preferred first) the protocol the client offers.
    pub fn accept_alpn(sock: S, cfg: TlsServerConfig, random: &[u8; 96], alpn: &[&[u8]]) -> std::io::Result<Self> {
        let (r, x, p) = split_random(random);
        let mut conn = TlsConn::new_server(cfg, r, x, p)?;
        conn.set_server_alpn(alpn);
        TlsStream { conn, sock, buf: vec![0; 1 << 14], wire_out: Vec::new(), wire_off: 0 }.handshake()
    }

    /// Writes what is kept of earlier records, then what the connection has made since. An
    /// error leaves every byte not yet written in `wire_out[wire_off..]`.
    fn flush_wire(&mut self) -> std::io::Result<()> {
        loop {
            if self.wire_off == self.wire_out.len() {
                self.wire_out.clear();
                self.wire_off = 0;
                self.conn.take_wire(&mut self.wire_out);
                if self.wire_out.is_empty() {
                    return Ok(());
                }
            }
            match self.sock.write(&self.wire_out[self.wire_off..]) {
                Ok(0) => return Err(std::io::Error::new(std::io::ErrorKind::WriteZero, "peer closed during TLS write")),
                Ok(n) => self.wire_off += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Reads once from the socket and feeds what came. False at its end.
    fn pull(&mut self) -> std::io::Result<bool> {
        let n = loop {
            match self.sock.read(&mut self.buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                r => break r?,
            }
        };
        if n == 0 {
            return Ok(false);
        }
        let fed = self.conn.feed_wire(&self.buf[..n]);
        if fed.is_err() {
            // The alert goes out if it can; the error reported is the connection's own.
            let _ = self.flush_wire();
            fed?;
        }
        // An alert, a KeyUpdate answer, the next flight. One that has to wait is kept.
        match self.flush_wire() {
            Err(e) if !is_retry(&e) => return Err(e),
            _ => {}
        }
        Ok(true)
    }

    fn handshake(mut self) -> std::io::Result<Self> {
        self.flush_wire()?;
        while !self.conn.handshake_done() {
            if !self.pull()? {
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "the peer closed the connection during the TLS handshake"));
            }
        }
        Ok(self)
    }

    pub fn conn(&self) -> &TlsConn {
        &self.conn
    }

    pub fn get_ref(&self) -> &S {
        &self.sock
    }

    pub fn get_mut(&mut self) -> &mut S {
        &mut self.sock
    }

    /// Decrypted plaintext bytes buffered inside the TLS connection.
    pub fn buffered(&self) -> usize {
        self.conn.buffered_app_len()
    }

    /// Sends close_notify.
    pub fn close(&mut self) -> std::io::Result<()> {
        self.conn.close_notify();
        self.flush_wire()?;
        self.sock.flush()
    }
}

impl<S: Read + Write> Read for TlsStream<S> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            let n = self.conn.read_app(out)?;
            if n > 0 || self.conn.peer_closed() {
                return Ok(n);
            }
            if !self.pull()? {
                return Ok(0);
            }
        }
    }
}

impl<S: Read + Write> Write for TlsStream<S> {
    /// Protects at most one record of `data` (16 KiB) per call, after what is kept of earlier
    /// ones has gone. A socket that has to wait after the record was made still counts it
    /// written: it is kept and goes first next time.
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.flush_wire()?;
        if data.is_empty() {
            return Ok(0);
        }
        let n = self.conn.write_app(&data[..data.len().min(MAX_PLAINTEXT)])?;
        match self.flush_wire() {
            Err(e) if !is_retry(&e) => Err(e),
            _ => Ok(n),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.flush_wire()?;
        self.sock.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(tag: &str, n: u8) -> [u8; 32] {
        crypto::sha256(&[tag.as_bytes(), &[n]].concat())
    }

    fn server_config() -> TlsServerConfig {
        let key = crypto::p256_key_from_secret(&crypto::p256_secret_from(|d| *d = seed("server key", 0))).unwrap();
        TlsServerConfig { cert_der: crypto::build_p256_x509_cert(&key, "makepados", Some(b"fleet")), key_x963: key }
    }

    fn pair(cfg: &TlsServerConfig, n: u8) -> (TlsConn, TlsConn) {
        let client = TlsConn::new_client(TlsClientConfig::pinned(Some("makepados".into()), crypto::sha256(&cfg.cert_der)), seed("cr", n), seed("cx", n), seed("cp", n)).unwrap();
        let server = TlsConn::new_server(cfg.clone(), seed("sr", n), seed("sx", n), seed("sp", n)).unwrap();
        (client, server)
    }

    /// Moves wire bytes both ways until neither side has any.
    fn pump(a: &mut TlsConn, b: &mut TlsConn) -> Result<(), TlsError> {
        loop {
            let (mut ab, mut ba) = (Vec::new(), Vec::new());
            a.take_wire(&mut ab);
            b.take_wire(&mut ba);
            if ab.is_empty() && ba.is_empty() {
                return Ok(());
            }
            if !ab.is_empty() {
                b.feed_wire(&ab)?;
            }
            if !ba.is_empty() {
                a.feed_wire(&ba)?;
            }
        }
    }

    fn exchange(from: &mut TlsConn, to: &mut TlsConn, data: &[u8]) -> Vec<u8> {
        from.write_app(data).unwrap();
        pump(from, to).unwrap();
        let mut got = vec![0u8; data.len() + 1];
        let n = to.read_app(&mut got).unwrap();
        got.truncate(n);
        got
    }

    /// A TLS 1.2 client of `ECDHE-ECDSA-AES128-GCM-SHA256` with extended master secret, just
    /// enough to drive the server arm: returns its record protection both ways.
    fn tls12_client_handshake(server: &mut TlsConn, cfg: &TlsServerConfig) -> (Protect, Protect) {
        let random = seed("c12", 0);
        let eph = seed("c12x", 0);
        let ch = handshake(HS_CLIENT_HELLO, |m| {
            m.extend_from_slice(&[3, 3]);
            m.extend_from_slice(&random);
            m.push(0);
            prefixed(m, 2, |m| m.extend_from_slice(&[0xC0, 0x2B, 0x00, 0xFF]));
            m.extend_from_slice(&[1, 0]);
            prefixed(m, 2, |m| {
                extension(m, EXT_SUPPORTED_GROUPS, |m| prefixed(m, 2, |m| m.extend_from_slice(&[0x00, 0x1D])));
                extension(m, EXT_EC_POINT_FORMATS, |m| m.extend_from_slice(&[1, 0]));
                extension(m, EXT_SIGNATURE_ALGORITHMS, |m| prefixed(m, 2, |m| m.extend_from_slice(&[4, 3])));
                extension(m, EXT_EXTENDED_MASTER_SECRET, |_| {});
            });
        });
        let mut transcript = crypto::Sha256::new();
        transcript.update(&ch);
        let mut wire = Vec::new();
        plain_record(&mut wire, CT_HANDSHAKE, 0x0301, &ch);
        server.feed_wire(&wire).unwrap();
        let mut flight = Vec::new();
        server.take_wire(&mut flight);
        // One plaintext record with ServerHello, Certificate, ServerKeyExchange, ServerHelloDone.
        assert_eq!(flight[0], CT_HANDSHAKE, "the server's first flight is a handshake record");
        let mut msgs = Reader(&flight[5..]);
        let mut server_random = [0u8; 32];
        let mut server_share = Vec::new();
        while !msgs.done() {
            let start = msgs.0;
            let kind = msgs.u8().unwrap();
            let body = msgs.vec24().unwrap();
            transcript.update(&start[..4 + body.len()]);
            let mut r = Reader(body);
            match kind {
                HS_SERVER_HELLO => {
                    assert_eq!(r.u16().unwrap(), 0x0303);
                    server_random = r.take(32).unwrap().try_into().unwrap();
                    assert_eq!(&server_random[24..], &DOWNGRADE_TLS12, "a TLS 1.3 server marks a TLS 1.2 handshake");
                    r.vec8().unwrap();
                    assert_eq!(r.u16().unwrap(), TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256);
                }
                HS_SERVER_KEY_EXCHANGE => {
                    let params_start = r.0;
                    assert_eq!(r.u8().unwrap(), 3);
                    assert_eq!(r.u16().unwrap(), GROUP_X25519);
                    server_share = r.vec8().unwrap().to_vec();
                    let params = &params_start[..params_start.len() - r.0.len()];
                    assert_eq!(r.u16().unwrap(), SIG_ECDSA_P256_SHA256);
                    let sig = crypto::ecdsa_raw_from_der(r.vec16().unwrap()).unwrap();
                    let signed = [&random[..], &server_random[..], params].concat();
                    assert!(crypto::p256_verify(cfg.key_x963[..65].try_into().unwrap(), &signed, &sig), "the ServerKeyExchange signature verifies");
                }
                _ => {}
            }
        }
        let cke = handshake(HS_CLIENT_KEY_EXCHANGE, |m| prefixed(m, 1, |m| m.extend_from_slice(&crypto::x25519_public(&eph))));
        transcript.update(&cke);
        let pms = crypto::x25519(&eph, server_share.as_slice().try_into().unwrap());
        let mut master = [0u8; 48];
        prf12(&pms, b"extended master secret", &transcript.clone().finish(), &mut master);
        let mut block = [0u8; 40];
        prf12(&master, b"key expansion", &[&server_random[..], &random[..]].concat(), &mut block);
        let mut write = Protect::Tls12 { gcm: Aes128Gcm::new(block[..16].try_into().unwrap()), salt: block[32..36].try_into().unwrap(), seq: 0 };
        let mut read = Protect::Tls12 { gcm: Aes128Gcm::new(block[16..32].try_into().unwrap()), salt: block[36..40].try_into().unwrap(), seq: 0 };
        let mut verify = [0u8; 12];
        prf12(&master, b"client finished", &transcript.clone().finish(), &mut verify);
        let fin = handshake(HS_FINISHED, |m| m.extend_from_slice(&verify));
        transcript.update(&fin);
        let mut wire = Vec::new();
        plain_record(&mut wire, CT_HANDSHAKE, 0x0303, &cke);
        plain_record(&mut wire, CT_CHANGE_CIPHER_SPEC, 0x0303, &[1]);
        write.seal(CT_HANDSHAKE, &fin, &mut wire).unwrap();
        server.feed_wire(&wire).unwrap();
        assert!(server.handshake_done() && server.version() == Some(NegotiatedVersion::Tls12Compat), "the TLS 1.2 server is done");
        let mut answer = Vec::new();
        server.take_wire(&mut answer);
        assert_eq!(&answer[..6], &[CT_CHANGE_CIPHER_SPEC, 3, 3, 0, 1, 1], "the server's ChangeCipherSpec");
        let header: [u8; 5] = answer[6..11].try_into().unwrap();
        let (kind, plain) = read.open(&header, &answer[11..]).unwrap();
        let mut expected = [0u8; 12];
        prf12(&master, b"server finished", &transcript.finish(), &mut expected);
        assert_eq!((kind, &plain[4..]), (CT_HANDSHAKE, &expected[..]), "the server's Finished verifies");
        (write, read)
    }

    #[test]
    fn in_memory_tls13_and_tls12_compat_roundtrip_and_key_update() {
        let cfg = server_config();

        // TLS 1.3 with X25519: the handshake, data both ways across record boundaries.
        let (mut client, mut server) = pair(&cfg, 1);
        pump(&mut client, &mut server).unwrap();
        assert!(client.handshake_done() && server.handshake_done(), "the X25519 handshake completes");
        assert_eq!((client.version(), server.version()), (Some(NegotiatedVersion::Tls13), Some(NegotiatedVersion::Tls13)), "TLS 1.3 on both sides");
        assert!(!client.retried, "no HelloRetryRequest for a share the server takes");
        assert_eq!(client.peer_cert_der(), Some(&cfg.cert_der[..]), "the client has the server's certificate");
        let big: Vec<u8> = (0..40_000u32).map(|i| (i * 7) as u8).collect();
        assert_eq!(exchange(&mut client, &mut server, &big), big, "40000 bytes client to server");
        assert_eq!(exchange(&mut server, &mut client, b"pong"), b"pong", "server to client");

        // KeyUpdate: asked for by the client, answered by the server; data flows on.
        client.request_key_update().unwrap();
        pump(&mut client, &mut server).unwrap();
        assert_eq!(exchange(&mut client, &mut server, b"after update"), b"after update", "client to server after a KeyUpdate");
        assert_eq!(exchange(&mut server, &mut client, b"both keys new"), b"both keys new", "server to client after its answering KeyUpdate");
        // A short socket write followed by a timeout may split a record at any byte.
        // The next write must send that record's tail before accepting more plaintext.
        struct ShortSocket { bytes: Vec<u8>, room: usize }
        impl Read for ShortSocket {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> { Ok(0) }
        }
        impl Write for ShortSocket {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.room == 0 { return Err(std::io::ErrorKind::TimedOut.into()); }
                let n = bytes.len().min(self.room);
                self.bytes.extend_from_slice(&bytes[..n]);
                self.room -= n;
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let mut stream = TlsStream {
            conn: server, sock: ShortSocket { bytes: Vec::new(), room: 7 }, buf: Vec::new(), wire_out: Vec::new(), wire_off: 0,
        };
        let accepted = stream.write(&big).unwrap();
        assert_eq!(accepted, MAX_PLAINTEXT, "one buffered record was accepted");
        assert_eq!(stream.write(&big[accepted..]).unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        stream.sock.room = usize::MAX;
        stream.write_all(&big[accepted..]).unwrap();
        stream.flush().unwrap();
        client.feed_wire(&stream.sock.bytes).unwrap();
        let mut received = vec![0; big.len()];
        assert_eq!(client.read_app(&mut received).unwrap(), big.len());
        assert_eq!(received, big, "all records after the short write decrypt exactly once");
        let mut server = stream.conn;

        // The automatic one, after `key_update_after` records.
        server.key_update_after = 3;
        for i in 0..6u8 {
            assert_eq!(exchange(&mut server, &mut client, &[i; 100]), vec![i; 100], "record {i} across automatic key updates");
        }

        // A damaged record is refused, and the connection ends.
        client.write_app(b"tamper").unwrap();
        let mut wire = Vec::new();
        client.take_wire(&mut wire);
        let last = wire.len() - 1;
        wire[last] ^= 0x80;
        assert_eq!(server.feed_wire(&wire), Err(TlsError::BadRecordMac), "a flipped bit fails authentication");
        assert_eq!(server.write_app(b"x"), Err(TlsError::BadRecordMac), "the failed connection stays failed");

        // P-256 by HelloRetryRequest: the client offers an X25519 share, the server wants P-256.
        let (mut client, mut server) = pair(&cfg, 2);
        server.prefer_group = Some(GROUP_P256);
        pump(&mut client, &mut server).unwrap();
        assert!(client.handshake_done() && server.handshake_done() && client.retried && server.retried, "the P-256 handshake completes after a HelloRetryRequest");
        assert_eq!(client.group, GROUP_P256);
        assert_eq!(exchange(&mut client, &mut server, b"p256"), b"p256", "data after the retried handshake");
        client.close_notify();
        pump(&mut client, &mut server).unwrap();
        assert!(server.peer_closed(), "close_notify reaches the server");
        assert_eq!(client.write_app(b"late"), Err(TlsError::Closed), "nothing is written after close_notify");

        // A message in the wrong state: a Finished as the first thing a server gets.
        let (_, mut server) = pair(&cfg, 3);
        let mut wire = Vec::new();
        plain_record(&mut wire, CT_HANDSHAKE, 0x0303, &handshake(HS_FINISHED, |m| m.extend_from_slice(&[0; 32])));
        assert_eq!(server.feed_wire(&wire), Err(TlsError::UnexpectedMessage), "a Finished before a ClientHello");
        let mut alert = Vec::new();
        server.take_wire(&mut alert);
        assert_eq!(alert, [CT_ALERT, 3, 3, 0, 2, 2, 10], "an unexpected_message alert goes out");
        // A pinned certificate that is not the server's.
        let mut client = TlsConn::new_client(TlsClientConfig::pinned(None, [7; 32]), seed("cr", 4), seed("cx", 4), seed("cp", 4)).unwrap();
        let mut server = TlsConn::new_server(cfg.clone(), seed("sr", 4), seed("sx", 4), seed("sp", 4)).unwrap();
        assert!(matches!(pump(&mut client, &mut server), Err(TlsError::BadCertificate) | Err(TlsError::PeerAlert(42))), "a pin mismatch ends the handshake");

        // The TLS 1.2 server arm, against a minimal TLS 1.2 client.
        let (_, mut server) = pair(&cfg, 5);
        let (mut write, mut read) = tls12_client_handshake(&mut server, &cfg);
        let mut wire = Vec::new();
        write.seal(CT_APPLICATION_DATA, b"ping over 1.2", &mut wire).unwrap();
        server.feed_wire(&wire).unwrap();
        let mut got = [0u8; 64];
        let n = server.read_app(&mut got).unwrap();
        assert_eq!(&got[..n], b"ping over 1.2", "TLS 1.2 data client to server");
        server.write_app(b"pong over 1.2").unwrap();
        let mut wire = Vec::new();
        server.take_wire(&mut wire);
        let (kind, plain) = read.open(wire[..5].try_into().unwrap(), &wire[5..]).unwrap();
        assert_eq!((kind, plain.as_slice()), (CT_APPLICATION_DATA, &b"pong over 1.2"[..]), "TLS 1.2 data server to client");
    }

    /// P-384 by HelloRetryRequest: the client's first share is X25519, the server wants P-384;
    /// the retried handshake completes and carries data both ways.
    #[test]
    fn tls13_p384_hello_retry_request() {
        let cfg = server_config();
        let (mut client, mut server) = pair(&cfg, 9);
        server.prefer_group = Some(GROUP_P384);
        pump(&mut client, &mut server).unwrap();
        assert!(client.handshake_done() && server.handshake_done(), "the P-384 handshake completes");
        assert!(client.retried && server.retried, "it took a HelloRetryRequest");
        assert_eq!((client.group, server.group), (GROUP_P384, GROUP_P384), "both sides agreed on P-384");
        assert_eq!(client.public_share(GROUP_P384).len(), 97, "a P-384 share is an uncompressed 97-byte point");
        assert_eq!(exchange(&mut client, &mut server, b"p384 up"), b"p384 up", "client to server after the retry");
        assert_eq!(exchange(&mut server, &mut client, b"p384 down"), b"p384 down", "server to client after the retry");
    }

    /// Real OpenSSL on both ends, when an `openssl` is on the PATH (else the test says so and
    /// passes): its s_client against our server in TLS 1.3 and in TLS 1.2 with
    /// ECDHE-ECDSA-AES128-GCM-SHA256, and our client against its s_server in TLS 1.3.
    #[test]
    fn openssl_live_interop_tls13_and_tls12() {
        use std::net::{TcpListener, TcpStream};
        use std::process::{Command, Stdio};
        let have = Command::new("openssl").arg("version").stdout(Stdio::piped()).stderr(Stdio::null()).output();
        let Some(version) = have.ok().filter(|o| o.status.success()) else {
            println!("openssl is not on the PATH: the live interop test has nothing to talk to");
            return;
        };
        let version = String::from_utf8_lossy(&version.stdout).into_owned();
        if !version.starts_with("OpenSSL") {
            println!("`openssl` is {version:?}, not OpenSSL: skipped");
            return;
        }
        let cfg = server_config();
        let dir = std::env::temp_dir().join(format!("makepad-os-net-tls-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pem = |label: &str, der: &[u8]| -> String {
            const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut text = String::new();
            for chunk in der.chunks(3) {
                let n = chunk.iter().enumerate().fold(0u32, |acc, (i, &b)| acc | u32::from(b) << (16 - 8 * i));
                for i in 0..4 {
                    text.push(if i <= chunk.len() { B64[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
                }
            }
            let lines: Vec<&str> = text.as_bytes().chunks(64).map(|l| std::str::from_utf8(l).unwrap()).collect();
            format!("-----BEGIN {label}-----\n{}\n-----END {label}-----\n", lines.join("\n"))
        };
        let sec1 = crypto::der_tlv(
            0x30,
            &[crypto::der_tlv(0x02, &[1]), crypto::der_tlv(0x04, &cfg.key_x963[65..]), crypto::der_tlv(0xA0, &[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07]), crypto::der_tlv(0xA1, &crypto::der_tlv(0x03, &[&[0u8][..], &cfg.key_x963[..65]].concat()))].concat(),
        );
        let (key_path, cert_path) = (dir.join("key.pem"), dir.join("cert.pem"));
        std::fs::write(&key_path, pem("EC PRIVATE KEY", &sec1)).unwrap();
        std::fs::write(&cert_path, pem("CERTIFICATE", &cfg.cert_der)).unwrap();

        // s_client against our server: TLS 1.3, then TLS 1.2.
        for (round, args) in [(0u8, &["-tls1_3"][..]), (1, &["-tls1_2", "-cipher", "ECDHE-ECDSA-AES128-GCM-SHA256"][..])] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let cfg = cfg.clone();
            let server = std::thread::spawn(move || -> Result<NegotiatedVersion, String> {
                let (sock, _) = listener.accept().map_err(|e| e.to_string())?;
                sock.set_read_timeout(Some(std::time::Duration::from_secs(10))).ok();
                let mut random = [0u8; 96];
                random.copy_from_slice(&[seed("live", round), seed("live x", round), seed("live p", round)].concat());
                let mut tls = TlsStream::accept(sock, cfg, &random).map_err(|e| format!("accept: {e}"))?;
                let mut line = Vec::new();
                let mut byte = [0u8; 1];
                while !line.ends_with(b"\n") {
                    if tls.read(&mut byte).map_err(|e| format!("read: {e}"))? == 0 {
                        break;
                    }
                    line.push(byte[0]);
                }
                tls.write_all(&[b"echo: ", &line[..]].concat()).map_err(|e| format!("write: {e}"))?;
                tls.close().map_err(|e| format!("close: {e}"))?;
                Ok(tls.conn().version().unwrap())
            });
            let mut child = Command::new("openssl")
                .args(["s_client", "-connect", &format!("127.0.0.1:{port}"), "-quiet"])
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(b"hello from s_client\n").unwrap();
            let out = child.wait_with_output().unwrap();
            let version = server.join().unwrap().unwrap_or_else(|why| panic!("our server, round {round}: {why}; s_client said {}", String::from_utf8_lossy(&out.stderr)));
            assert_eq!(version, if round == 0 { NegotiatedVersion::Tls13 } else { NegotiatedVersion::Tls12Compat }, "the version s_client {args:?} got");
            assert!(String::from_utf8_lossy(&out.stdout).contains("echo: hello from s_client"), "s_client {args:?} read {:?}", String::from_utf8_lossy(&out.stdout));
        }

        // Our client against s_server -tls1_3 -www.
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let child = Command::new("openssl")
            .args(["s_server", "-accept", &port.to_string(), "-naccept", "1", "-www", "-tls1_3", "-msg", "-cert"])
            .arg(&cert_path)
            .arg("-key")
            .arg(&key_path)
            .stdin(Stdio::null())
            .stdout(std::fs::File::create(dir.join("s_server.log")).unwrap())
            .stderr(std::fs::File::create(dir.join("s_server.err")).unwrap())
            .spawn()
            .unwrap();
        // s_server ends after its one connection; whatever happened, it is not left behind.
        struct Reap(std::process::Child);
        impl Drop for Reap {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut child = Reap(child);
        let server_log = |dir: &std::path::Path| format!("{}{}", std::fs::read_to_string(dir.join("s_server.log")).unwrap_or_default(), std::fs::read_to_string(dir.join("s_server.err")).unwrap_or_default());
        let started = std::time::Instant::now();
        let sock = loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(sock) => break sock,
                Err(_) if started.elapsed() < std::time::Duration::from_secs(10) => std::thread::sleep(std::time::Duration::from_millis(20)),
                Err(e) => panic!("s_server did not listen on {port}: {e}"),
            }
        };
        sock.set_read_timeout(Some(std::time::Duration::from_secs(10))).ok();
        let mut random = [0u8; 96];
        random.copy_from_slice(&[seed("client live", 0), seed("client live x", 0), seed("client live p", 0)].concat());
        let mut tls = TlsStream::connect(sock, TlsClientConfig::pinned(Some("localhost".into()), crypto::sha256(&cfg.cert_der)), &random)
            .unwrap_or_else(|e| panic!("our client's handshake with s_server: {e}; s_server said:\n{}", server_log(&dir)));
        tls.write_all(b"GET / HTTP/1.0\r\n\r\n").unwrap();
        let mut page = Vec::new();
        let read = tls.read_to_end(&mut page);
        if let Err(e) = read {
            panic!("reading s_server's page: {e} after {} bytes; s_server said:\n{}", page.len(), server_log(&dir));
        }
        // s_server's close_notify came; it waits for ours (or the connection's end) before it
        // exits.
        tls.close().unwrap();
        let version = tls.conn().version();
        drop(tls);
        let _ = child.0.wait();
        drop(child);
        let page = String::from_utf8_lossy(&page);
        assert!(page.starts_with("HTTP/1.0 200 ok") && page.contains("TLSv1.3"), "s_server's page: {page:?}");
        assert_eq!(version, Some(NegotiatedVersion::Tls13));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
