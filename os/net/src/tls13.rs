//! TLS without I/O: RFC 8446 TLS 1.3, client and server, with X25519MLKEM768, X25519,
//! P-256 and P-384 key shares (HelloRetryRequest for a missing share), ECDSA
//! P-256 certificates, KeyUpdate and close_notify. TLS 1.2 stream clients support ECDHE
//! with ECDSA or RSA and AES-GCM or ChaCha20-Poly1305. TLS 1.2 servers use
//! `TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256` (0xC02B).
//!
//! `TlsConn` takes bytes from the wire (`feed_wire`) and gives bytes for it (`take_wire`);
//! `TlsStream` drives one over any `Read + Write` (a `std::net::TcpStream`).
//!
//! What a client checks of the server's certificate: its chain to the embedded Mozilla roots,
//! validity and name (`TlsVerifyMode::WebPki`), or the leaf's SHA-256 pin; then the
//! CertificateVerify or ServerKeyExchange signature for the leaf's key. The ClientHello (`tls13_hello.rs`) carries
//! the extensions browsers send; a server picks its ALPN protocol with `set_server_alpn`.
//!
//! Records are numbered with 64-bit counters (`checked_add`): a TLS 1.3 connection updates
//! its sending keys every 2^24 records; a counter that would wrap ends the connection.
//!
//! The Chromium client generates both hybrid and standalone shares once per connection.
//! The record layer is independent of the key exchange.

#![forbid(unsafe_code)]

use crate::crypto::{self, Aes128Gcm};
use crate::roots::RootStore;
use crate::tls13_verify::{self, HashBuf, RecordAead, TranscriptHash};
use hello::{EXT_ALPN, EXT_EC_POINT_FORMATS, EXT_EXTENDED_MASTER_SECRET, EXT_RENEGOTIATION_INFO};

/// The ClientHello builder; a file beside this one, so the device's store needs no other root.
#[path = "tls13_hello.rs"]
mod hello;
pub use hello::{decompress_certificate, ech_grease, CertDecompressor, TlsHelloProfile, X25519MlKem768,
    EXT_APPLICATION_SETTINGS_NEW, EXT_ENCRYPTED_CLIENT_HELLO, EXT_TRUST_ANCHORS};
#[path = "tls13_psk.rs"]
mod psk;
pub use psk::*;
#[path = "tls13_stream.rs"]
mod stream;
#[path = "tls13_tls12.rs"]
mod tls12;
pub use stream::TlsStream;
use stream::Protect;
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
pub const GROUP_X25519MLKEM768: u16 = 0x11ec;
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
const DOWNGRADE_TLS11: [u8; 8] = *b"DOWNGRD\x00";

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
    /// Permit ECDHE-AEAD fallback on streams. QUIC always requires TLS 1.3.
    pub allow_tls12: bool,
    /// Optional ALPN protocol identifiers (e.g. `vec![b"http/1.1".to_vec()]`).
    pub alpn: Vec<Vec<u8>>,
    pub hello_profile: TlsHelloProfile,
    pub cert_compress_algs: Vec<u16>,
    pub cert_decompressor: Option<CertDecompressor>,
    pub resumption_ticket: Option<TlsSessionTicket>,
    /// Optional record acceleration, installed as soon as the suite is known.
    pub aes128_gcm: Option<crypto::Aes128GcmBackend>,
    pub aes256_gcm: Option<crate::aead_ext::Aes256GcmBackend>,
}

impl Default for TlsClientConfig {
    fn default() -> Self {
        Self::new(None, TlsVerifyMode::WebPki { roots: mozilla_roots(), now_utc_secs: None })
    }
}

impl TlsClientConfig {
    fn new(server_name: Option<String>, verify: TlsVerifyMode) -> Self {
        Self {
            server_name, verify, allow_tls12: true, alpn: Vec::new(), hello_profile: TlsHelloProfile::Safari,
            cert_compress_algs: Vec::new(), cert_decompressor: None, resumption_ticket: None,
            aes128_gcm: None, aes256_gcm: None,
        }
    }

    /// Standard WebPKI verification with embedded roots and the system UTC clock.
    pub fn webpki(host: impl Into<String>) -> Self {
        Self { server_name: Some(host.into()), ..Self::default() }
    }

    /// Checks the exact leaf SHA-256 and the server's handshake signature.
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
// The connection
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    ClientWaitServerHello,
    ClientWaitEncryptedExtensions,
    ClientWaitCertificate,
    ClientWaitCertificateVerify,
    ClientWaitFinished,
    Client12WaitCertificate,
    Client12WaitCertificateStatus,
    Client12WaitServerKeyExchange,
    Client12WaitServerHelloDone,
    Client12WaitNewSessionTicket,
    Client12WaitChangeCipherSpec,
    Client12WaitFinished,
    ServerWaitClientHello,
    ServerWaitEncryptedExtensions,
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
    h2_alps: Option<u16>,
    #[cfg(test)]
    psk: Option<Vec<u8>>,
    #[cfg(test)]
    psk_dhe: bool,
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
    master: HashBuf,
    resumption_master: HashBuf,
    resumed: bool,
    received_tickets: Vec<TlsSessionTicket>,
    #[cfg(test)]
    server_ticket: Option<TlsSessionTicket>,
    hs_secrets: (HashBuf, HashBuf),
    ap_secrets: (HashBuf, HashBuf),
    random: [u8; 32],
    peer_random: [u8; 32],
    session_id: Vec<u8>,
    eph_x25519: [u8; 32],
    eph_p256: [u8; 32],
    eph_p384: [u8; 48],
    /// The classic share on offer until the selected group is known.
    group: u16,
    hybrid: Option<X25519MlKem768>,
    client_cfg: TlsClientConfig,
    server_cfg: Option<TlsServerConfig>,
    intermediates: Vec<Vec<u8>>,
    peer_chain: Vec<Vec<u8>>,
    negotiated_alpn: Option<Vec<u8>>,
    /// A server's ALPN protocols, in its order of preference.
    server_alpn: Vec<Vec<u8>>,
    server_h2_settings: Option<Vec<u8>>,
    alps_code: Option<u16>,
    peer_settings: Option<Vec<u8>>,
    peer_closed: bool,
    write_closed: bool,
    client12: tls12::ClientHandshake,
    /// TLS 1.2 extended master secret negotiation and keys pending ChangeCipherSpec.
    ems12: bool,
    master12: [u8; 48],
    pending_read12: Option<Protect>,
    pending_write12: Option<Protect>,
    /// Whether a HelloRetryRequest was part of this handshake.
    pub(crate) retried: bool,
    /// Test hook: the group a server prefers over X25519 (makes an X25519-first client retry).
    pub(crate) prefer_group: Option<u16>,
    /// First choice when the client offers it.
    pub(crate) prefer_suites: Vec<TlsCipherSuite>,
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
            master: z,
            resumption_master: z,
            resumed: false,
            received_tickets: Vec::new(),
            #[cfg(test)]
            server_ticket: None,
            hs_secrets: (z, z),
            ap_secrets: (z, z),
            random: random32,
            peer_random: [0; 32],
            session_id: Vec::new(),
            eph_x25519,
            eph_p256,
            eph_p384,
            group: GROUP_X25519,
            hybrid: None,
            client_cfg: TlsClientConfig::default(),
            server_cfg: None,
            intermediates: Vec::new(),
            peer_chain: Vec::new(),
            negotiated_alpn: None,
            server_alpn: Vec::new(),
            server_h2_settings: None,
            alps_code: None,
            peer_settings: None,
            peer_closed: false,
            write_closed: false,
            client12: tls12::ClientHandshake::default(),
            ems12: false,
            master12: [0; 48],
            pending_read12: None,
            pending_write12: None,
            retried: false,
            prefer_group: None,
            prefer_suites: Vec::new(),
            key_update_after: KEY_UPDATE_AFTER,
        }
    }

    /// A client; its ClientHello is ready in `take_wire` at once.
    pub fn new_client(mut cfg: TlsClientConfig, random32: [u8; 32], eph_x25519: [u8; 32], eph_p256: [u8; 32]) -> Result<Self, TlsError> {
        if cfg.cert_decompressor.is_some() && cfg.cert_compress_algs.len() > 127 {
            return Err(TlsError::IllegalParameter);
        }
        let mut conn = TlsConn::new(true, random32, eph_x25519, eph_p256);
        cfg.resumption_ticket = cfg.resumption_ticket.filter(|t| t.usable()
            && t.alpn.as_ref().is_none_or(|alpn| cfg.alpn.contains(alpn)));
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

    /// Additional certificates in issuer order, following the configured leaf.
    pub fn set_server_intermediates(&mut self, chain: &[Vec<u8>]) -> Result<(), TlsError> {
        if self.state != State::ServerWaitClientHello || chain.iter().any(Vec::is_empty) {
            return Err(TlsError::IllegalParameter);
        }
        self.intermediates = chain.to_vec();
        Ok(())
    }

    fn server_certificate(&self, tls13: bool) -> Result<Vec<u8>, TlsError> {
        let leaf = &self.server_cfg.as_ref().ok_or(TlsError::InternalError)?.cert_der;
        let msg = handshake(HS_CERTIFICATE, |m| {
            if tls13 { m.push(0); } // empty certificate_request_context
            prefixed(m, 3, |m| {
                for der in std::iter::once(leaf).chain(&self.intermediates) {
                    prefixed(m, 3, |m| m.extend_from_slice(der));
                    if tls13 { m.extend_from_slice(&[0, 0]); } // no per-certificate extensions
                }
            });
        });
        if msg.len() - 4 > MAX_HANDSHAKE_MESSAGE {
            return Err(TlsError::IllegalParameter);
        }
        Ok(msg)
    }

    /// Prefer these TLS 1.3 suites, the first one offered, before the usual fallbacks.
    pub fn prefer_server_suites(&mut self, suites: &[TlsCipherSuite]) {
        self.prefer_suites = suites.to_vec();
    }

    /// A server's ALPN protocols, most preferred first (RFC 7301): the first one the client also
    /// offers is chosen. Set before the ClientHello arrives.
    pub fn set_server_alpn(&mut self, protocols: &[&[u8]]) {
        self.server_alpn = protocols.iter().map(|p| p.to_vec()).collect();
    }

    /// Enable ALPS when both peers negotiate h2. An empty payload is a valid offer.
    pub fn set_server_h2_settings(&mut self, settings: &[u8]) -> Result<(), TlsError> {
        // The extension vector also contains the 9-byte h2 ALPN extension and ALPS header.
        if self.state != State::ServerWaitClientHello || settings.len() > u16::MAX as usize - 13 {
            return Err(TlsError::IllegalParameter);
        }
        self.server_h2_settings = Some(settings.to_vec());
        Ok(())
    }

    /// Opaque ALPS payload, authenticated by the peer's Finished.
    pub fn peer_application_settings(&self) -> Option<&[u8]> {
        self.peer_settings.as_deref().filter(|_| self.handshake_done())
    }

    pub fn negotiated_group(&self) -> Option<u16> {
        self.handshake_done().then_some(self.group)
    }

    pub fn handshake_done(&self) -> bool {
        self.state == State::Connected
    }

    /// True only after a completed handshake authenticated by the offered PSK.
    pub fn resumed(&self) -> bool {
        self.handshake_done() && self.resumed
    }

    pub fn take_session_tickets(&mut self) -> Vec<TlsSessionTicket> {
        std::mem::take(&mut self.received_tickets)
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

    /// A key change must fall on a record boundary: no handshake bytes may be left over.
    fn key_change_aligned(&self) -> Result<(), TlsError> {
        if self.hs_buf.is_empty() {
            Ok(())
        } else {
            Err(TlsError::UnexpectedMessage)
        }
    }

    fn client_read_alpn(&mut self, mut ed: Reader<'_>) -> Result<(), TlsError> {
        let mut plist = Reader(ed.vec16()?);
        let proto = plist.vec8()?;
        plist.end()?;
        ed.end()?;
        if proto.is_empty() || self.negotiated_alpn.is_some() || !self.client_cfg.alpn.iter().any(|p| p.as_slice() == proto) {
            return Err(TlsError::IllegalParameter);
        }
        self.negotiated_alpn = Some(proto.to_vec());
        Ok(())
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
                    let ed = Reader(exts.vec16()?);
                    if ext_kind == EXT_ALPN {
                        self.client_read_alpn(ed)?;
                    } else if matches!(ext_kind, hello::EXT_APPLICATION_SETTINGS_NEW | hello::EXT_APPLICATION_SETTINGS_OLD) {
                        if self.alps_code.is_some() || self.client_cfg.hello_profile != TlsHelloProfile::Chromium {
                            return Err(TlsError::IllegalParameter);
                        }
                        self.alps_code = Some(ext_kind);
                        self.peer_settings = Some(ed.0.to_vec());
                    }
                }
                if self.alps_code.is_some() && self.negotiated_alpn() != Some(b"h2") {
                    return Err(TlsError::IllegalParameter);
                }
                self.transcript.update(msg);
                self.state = if self.resumed { State::ClientWaitFinished } else { State::ClientWaitCertificate };
                Ok(())
            }
            (State::ClientWaitCertificate | State::Client12WaitCertificate, HS_CERTIFICATE) => self.client_on_certificate_body(body, msg),
            (State::ClientWaitCertificate, HS_COMPRESSED_CERTIFICATE) => self.client_on_compressed_certificate(msg),
            (State::ClientWaitCertificateVerify, HS_CERTIFICATE_VERIFY) => self.client_on_certificate_verify(msg),
            (State::ClientWaitFinished, HS_FINISHED) => self.client_on_finished(msg),
            (State::Client12WaitCertificateStatus, tls12::HS_CERTIFICATE_STATUS) => self.client12_on_status(msg),
            (State::Client12WaitServerKeyExchange, HS_SERVER_KEY_EXCHANGE) => self.client12_on_server_key_exchange(msg),
            (State::Client12WaitServerHelloDone, HS_SERVER_HELLO_DONE) => self.client12_on_server_hello_done(msg),
            (State::Client12WaitNewSessionTicket, HS_NEW_SESSION_TICKET) => self.client12_on_ticket(msg),
            (State::Client12WaitFinished, HS_FINISHED) | (State::Server12WaitFinished, HS_FINISHED) => self.on_finished12(msg),
            (State::ServerWaitClientHello, HS_CLIENT_HELLO) => self.server_on_client_hello(msg),
            (State::ServerWaitEncryptedExtensions, HS_ENCRYPTED_EXTENSIONS) => {
                let mut r = Reader(body);
                let mut exts = Reader(r.vec16()?);
                r.end()?;
                if Some(exts.u16()?) != self.alps_code { return Err(TlsError::IllegalParameter); }
                self.peer_settings = Some(exts.vec16()?.to_vec());
                exts.end()?;
                self.transcript.update(msg);
                self.state = State::ServerWaitFinished;
                Ok(())
            }
            (State::ServerWaitFinished, HS_FINISHED) => {
                let expected = self.suite.finished_mac(&self.hs_secrets.0, &self.transcript_hash());
                if !crypto::constant_time_eq(body, expected.as_slice()) {
                    return Err(TlsError::DecryptError);
                }
                self.transcript.update(msg);
                self.key_change_aligned()?;
                self.read_secret = self.ap_secrets.0;
                self.read = Some(self.traffic_keys(&self.read_secret));
                self.derive_resumption_master();
                self.state = State::Connected;
                Ok(())
            }
            (State::Server12WaitClientKeyExchange, HS_CLIENT_KEY_EXCHANGE) => self.server12_on_client_key_exchange(msg),
            (State::Connected, HS_NEW_SESSION_TICKET) if self.is_client && self.version == Some(NegotiatedVersion::Tls13) => {
                parse_new_session_ticket(body, &self.resumption_master, self.suite,
                    self.negotiated_alpn.clone(), std::time::Instant::now())?.queue(&mut self.received_tickets);
                Ok(())
            }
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
            GROUP_X25519 => Ok(checked_x25519(&self.eph_x25519, share)?.to_vec()),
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

    fn clear_ephemeral_keys(&mut self) {
        self.eph_x25519.fill(0);
        self.eph_p256.fill(0);
        self.eph_p384.fill(0);
    }

    /// The handshake secrets from the shared secret and the transcript through ServerHello.
    fn derive_handshake_secrets(&mut self, shared: &[u8], psk: Option<HashBuf>) -> HashBuf {
        self.clear_ephemeral_keys();
        let zeros = [0u8; 48];
        let z = &zeros[..self.suite.hash_len()];
        let early = self.suite.hkdf_extract(z, psk.as_ref().map_or(z, HashBuf::as_slice));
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
        self.master = master;
        let h = self.transcript_hash();
        self.ap_secrets = (
            self.suite.derive_secret(&master, "c ap traffic", &h),
            self.suite.derive_secret(&master, "s ap traffic", &h),
        );
    }

    fn derive_resumption_master(&mut self) {
        self.resumption_master = self.suite.derive_secret(&self.master, "res master", &self.transcript_hash());
        self.master = HashBuf::zero(0);
        self.hs_secret = HashBuf::zero(0);
        self.hs_secrets = (HashBuf::zero(0), HashBuf::zero(0));
    }

    fn client_on_compressed_certificate(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        let body = decompress_certificate(&msg[4..], &self.client_cfg, MAX_HANDSHAKE_MESSAGE)?;
        self.client_on_certificate_body(&body, msg)
    }

    fn client_on_certificate_body(&mut self, body: &[u8], transcript_msg: &[u8]) -> Result<(), TlsError> {
        let tls13 = self.state == State::ClientWaitCertificate;
        let chain = hello::parse_certificate_chain(body, tls13)?;
        tls13_verify::verify_server_chain(&chain, &self.client_cfg)?;
        self.peer_chain = chain;
        self.transcript.update(transcript_msg);
        self.state = if tls13 {
            State::ClientWaitCertificateVerify
        } else if self.client12.status {
            State::Client12WaitCertificateStatus
        } else {
            State::Client12WaitServerKeyExchange
        };
        Ok(())
    }

    fn client_on_certificate_verify(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        let mut r = Reader(&msg[4..]);
        let scheme = r.u16()?;
        let sig = r.vec16()?;
        r.end()?;
        if !tls13_verify::offered_sig_schemes(self.client_cfg.hello_profile).contains(&scheme) {
            return Err(TlsError::IllegalParameter);
        }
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
        plain_record(&mut self.tx, CT_CHANGE_CIPHER_SPEC, 0x0303, &[1]);
        // ALPS client settings enter the Finished transcript after application key derivation.
        if let Some(code) = self.alps_code {
            let ee = handshake(HS_ENCRYPTED_EXTENSIONS, |m| {
                prefixed(m, 2, |m| extension(m, code, |_| {}));
            });
            self.transcript.update(&ee);
            self.send_handshake(&ee)?;
        }
        let verify = self.suite.finished_mac(&self.hs_secrets.0, &self.transcript_hash());
        let fin = handshake(HS_FINISHED, |m| m.extend_from_slice(verify.as_slice()));
        self.transcript.update(&fin);
        self.derive_resumption_master();
        self.send_handshake(&fin)?;
        self.key_change_aligned()?;
        self.write_secret = self.ap_secrets.0;
        self.read_secret = self.ap_secrets.1;
        self.write = Some(self.traffic_keys(&self.write_secret));
        self.read = Some(self.traffic_keys(&self.read_secret));
        self.state = State::Connected;
        Ok(())
    }

}

fn checked_x25519(secret: &[u8; 32], share: &[u8]) -> Result<[u8; 32], TlsError> {
    let share = share.try_into().map_err(|_| TlsError::IllegalParameter)?;
    let shared = crypto::x25519(secret, share);
    if crypto::constant_time_eq(&shared, &[0; 32]) {
        return Err(TlsError::IllegalParameter);
    }
    Ok(shared)
}

#[cfg(test)]
#[path = "tls13_tests.rs"]
mod tests;
