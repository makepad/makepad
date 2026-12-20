//! TLS ClientHello profiles and RFC 8879 Certificate decoding.
#![forbid(unsafe_code)]

use super::*;
use crate::{crypto::sha256, ml_kem768, tls13_verify::offered_sig_schemes};

/// One pending draft-ietf-tls-ecdhe-mlkem client share. Keep the decapsulation
/// key off the stack of every ordinary TLS and QUIC connection.
pub struct X25519MlKem768 {
    dk: Box<ml_kem768::DecapsulationKey>,
    x: [u8; 32],
}

impl X25519MlKem768 {
    /// Use a fresh secret seed independent of the standalone X25519 scalar.
    pub fn offer(seed: &[u8; 32]) -> (Self, Vec<u8>) {
        let d = crypto::hmac_sha256(seed, &[b"X25519MLKEM768 client d"]);
        let z = crypto::hmac_sha256(seed, &[b"X25519MLKEM768 client z"]);
        let x = crypto::hmac_sha256(seed, &[b"X25519MLKEM768 client x"]);
        let (ek, dk) = ml_kem768::keygen(&d, &z);
        let share = [ek.as_slice(), &crypto::x25519_public(&x)].concat();
        (Self { dk: Box::new(dk), x }, share)
    }

    pub fn finish(self, server_share: &[u8]) -> Result<Vec<u8>, TlsError> {
        if server_share.len() != ml_kem768::CT_LEN + 32 { return Err(TlsError::IllegalParameter); }
        let (ct, peer) = server_share.split_at(ml_kem768::CT_LEN);
        let dh = checked_x25519(&self.x, peer)?;
        let kem = ml_kem768::decaps(&self.dk, ct).ok_or(TlsError::InternalError)?;
        Ok([kem, dh].concat())
    }

    /// Given fresh secret randomness, return the server share and the TLS input secret.
    pub fn accept(seed: &[u8; 32], client_share: &[u8]) -> Result<(Vec<u8>, Vec<u8>), TlsError> {
        if client_share.len() != ml_kem768::EK_LEN + 32 { return Err(TlsError::IllegalParameter); }
        let (ek, peer) = client_share.split_at(ml_kem768::EK_LEN);
        let x = crypto::hmac_sha256(seed, &[b"X25519MLKEM768 server x"]);
        let m = crypto::hmac_sha256(seed, &[b"X25519MLKEM768 server m"]);
        let dh = checked_x25519(&x, peer)?;
        let (ct, kem) = ml_kem768::encaps(ek, &m).ok_or(TlsError::IllegalParameter)?;
        Ok(([ct.as_slice(), &crypto::x25519_public(&x)].concat(), [kem, dh].concat()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum TlsHelloProfile {
    #[default]
    Safari,
    Chromium,
}

/// Decode one negotiated RFC 8879 algorithm into exactly the requested number of bytes.
pub type CertDecompressor = fn(alg: u16, compressed: &[u8], uncompressed_len: usize) -> Option<Vec<u8>>;

const HS_CLIENT_HELLO: u8 = 1;

pub(crate) const EXT_SERVER_NAME: u16 = 0;
pub(crate) const EXT_STATUS_REQUEST: u16 = 5;
pub(crate) const EXT_SUPPORTED_GROUPS: u16 = 10;
pub(crate) const EXT_EC_POINT_FORMATS: u16 = 11;
pub(crate) const EXT_SIGNATURE_ALGORITHMS: u16 = 13;
pub(crate) const EXT_ALPN: u16 = 16;
pub const EXT_APPLICATION_SETTINGS_NEW: u16 = 0x44cd;
pub(super) const EXT_APPLICATION_SETTINGS_OLD: u16 = 0x4469;
pub(crate) const EXT_SIGNED_CERTIFICATE_TIMESTAMP: u16 = 18;
pub(crate) const EXT_EXTENDED_MASTER_SECRET: u16 = 23;
pub(crate) const EXT_SESSION_TICKET: u16 = 35;
pub(crate) const EXT_SUPPORTED_VERSIONS: u16 = 43;
pub(crate) const EXT_COOKIE: u16 = 44;
pub(crate) const EXT_PSK_KEY_EXCHANGE_MODES: u16 = 45;
pub(crate) const EXT_KEY_SHARE: u16 = 51;
pub(crate) const EXT_RENEGOTIATION_INFO: u16 = 0xFF01;

const EXT_PADDING: u16 = 21;
const EXT_COMPRESS_CERTIFICATE: u16 = 27;
pub const EXT_TRUST_ANCHORS: u16 = 0xca34;
pub const EXT_ENCRYPTED_CLIENT_HELLO: u16 = 0xfe0d;

pub const fn is_grease(v: u16) -> bool {
    (v & 0x0f0f) == 0x0a0a && (v >> 8) == (v & 0xff)
}

const SAFARI_SUITES: &[u16] = &[
    0x1301, 0x1302, 0x1303, 0xc02c, 0xc02b, 0xcca9, 0xc030, 0xc02f, 0xcca8,
    0xc00a, 0xc009, 0xc014, 0xc013, 0x009d, 0x009c, 0x0035, 0x002f,
];
const CHROMIUM_SUITES: &[u16] = &[
    0x1301, 0x1302, 0x1303, 0xc02b, 0xc02f, 0xc02c, 0xc030, 0xcca9, 0xcca8,
    0xc013, 0xc014, 0x009c, 0x009d, 0x002f, 0x0035,
];

impl TlsClientConfig {
    pub(super) fn sni(&self) -> Option<&str> {
        self.server_name.as_deref().filter(|n| !n.is_empty() && n.parse::<std::net::IpAddr>().is_err())
    }

    fn offered_suites(&self) -> &'static [u16] {
        let suites = match self.hello_profile {
            TlsHelloProfile::Safari => SAFARI_SUITES,
            TlsHelloProfile::Chromium => CHROMIUM_SUITES,
        };
        if self.allow_tls12 { suites } else { &suites[..3] }
    }
}

/// The body of an RFC 9849 §6.2 GREASE `encrypted_client_hello`, for hosts whose ECH keys are not
/// known. `seed` is secret; one seed gives one body, which a retried hello must repeat.
pub fn ech_grease(seed: &[u8; 32]) -> Vec<u8> {
    let draw = |label: &str, n: usize| {
        let mut out = vec![0; n];
        crypto::hkdf_expand(&crypto::hmac_sha256(seed, &[b"ech grease"]), label.as_bytes(), &mut out);
        out
    };
    let choice = draw("choice", 2);
    let key = crypto::x25519_public(&draw("key", 32).try_into().unwrap());
    // Outer form, HKDF-SHA256 with AES-128-GCM, and a hello padded to 32 bytes behind its tag.
    let mut body = vec![0, 0, 1, 0, 1, choice[0]];
    prefixed(&mut body, 2, |m| m.extend_from_slice(&key));
    prefixed(&mut body, 2, |m| m.extend(draw("payload", 144 + 32 * usize::from(choice[1] % 4))));
    body
}

fn grease(random: &[u8; 32]) -> [u16; 6] {
    let seed = sha256(&[b"mkp-tls-grease".as_slice(), random].concat());
    let mut values = std::array::from_fn(|i| u16::from_be_bytes([(seed[i] & 0xf0) | 0x0a; 2]));
    if values[1] == values[2] {
        let b = (values[2] as u8).wrapping_add(0x10);
        values[2] = u16::from_be_bytes([b; 2]);
    }
    debug_assert!(values.iter().copied().all(is_grease));
    values
}

fn codes(out: &mut Vec<u8>, width: usize, list: &[u16]) {
    prefixed(out, width, |out| {
        for code in list { out.extend_from_slice(&code.to_be_bytes()); }
    });
}

pub(crate) fn build_client_hello(
    random: &[u8; 32], session_id: &[u8], cfg: &TlsClientConfig,
    group: u16, public_share: &[u8], hybrid: Option<&[u8]>, ech: Option<&[u8]>, cookie: Option<&[u8]>,
    prefix: Option<&TranscriptHash>,
) -> Vec<u8> {
    let [cipher_grease, ext1, ext2, group_grease, version_grease, signature_grease] = grease(random);
    let mut order = [
        EXT_SERVER_NAME, EXT_EXTENDED_MASTER_SECRET, EXT_RENEGOTIATION_INFO, EXT_SUPPORTED_GROUPS,
        EXT_EC_POINT_FORMATS, EXT_ALPN, EXT_STATUS_REQUEST, EXT_SIGNATURE_ALGORITHMS,
        EXT_SIGNED_CERTIFICATE_TIMESTAMP, EXT_KEY_SHARE, EXT_PSK_KEY_EXCHANGE_MODES,
        EXT_SUPPORTED_VERSIONS, EXT_COMPRESS_CERTIFICATE, EXT_SESSION_TICKET, EXT_COOKIE,
        EXT_APPLICATION_SETTINGS_NEW, EXT_ENCRYPTED_CLIENT_HELLO, EXT_TRUST_ANCHORS,
    ];
    if cfg.hello_profile == TlsHelloProfile::Chromium {
        let seed = sha256(&[b"mkp-ext-perm".as_slice(), random].concat());
        // Shuffle all slots before omitting optional extensions so CH2 can add a cookie.
        for (i, draw) in (1..order.len()).rev().zip(seed.chunks_exact(2)) {
            let j = u16::from_be_bytes([draw[0], draw[1]]) as usize % (i + 1);
            order.swap(i, j);
        }
    }
    let psk = cfg.resumption_ticket.as_ref().map(build_psk_extension).unwrap_or_default();
    let mut ch = handshake(HS_CLIENT_HELLO, |m| {
        m.extend_from_slice(&[3, 3]);
        m.extend_from_slice(random);
        prefixed(m, 1, |m| m.extend_from_slice(session_id));
        prefixed(m, 2, |m| {
            m.extend_from_slice(&cipher_grease.to_be_bytes());
            for suite in cfg.offered_suites() { m.extend_from_slice(&suite.to_be_bytes()); }
        });
        m.extend_from_slice(&[1, 0]);
        prefixed(m, 2, |m| {
            extension(m, ext1, |_| {});
            for id in order {
                match id {
                    EXT_EXTENDED_MASTER_SECRET | EXT_RENEGOTIATION_INFO | EXT_EC_POINT_FORMATS | EXT_SESSION_TICKET
                        if !cfg.allow_tls12 => {}
                    EXT_SERVER_NAME => {
                        if let Some(name) = cfg.sni() {
                            extension(m, id, |m| prefixed(m, 2, |m| {
                                m.push(0);
                                prefixed(m, 2, |m| m.extend_from_slice(name.as_bytes()));
                            }));
                        }
                    }
                    EXT_EXTENDED_MASTER_SECRET | EXT_SIGNED_CERTIFICATE_TIMESTAMP | EXT_SESSION_TICKET => extension(m, id, |_| {}),
                    EXT_RENEGOTIATION_INFO => extension(m, id, |m| m.push(0)),
                    EXT_SUPPORTED_GROUPS => extension(m, id, |m| match cfg.hello_profile {
                        TlsHelloProfile::Chromium => codes(m, 2, &[group_grease, GROUP_X25519MLKEM768, GROUP_X25519, GROUP_P256, GROUP_P384]),
                        TlsHelloProfile::Safari => codes(m, 2, &[group_grease, GROUP_X25519, GROUP_P256, GROUP_P384]),
                    }),
                    EXT_EC_POINT_FORMATS => extension(m, id, |m| m.extend_from_slice(&[1, 0])),
                    EXT_ALPN if !cfg.alpn.is_empty() => extension(m, id, |m| prefixed(m, 2, |m| {
                        for proto in &cfg.alpn { prefixed(m, 1, |m| m.extend_from_slice(proto)); }
                    })),
                    EXT_APPLICATION_SETTINGS_NEW if cfg.hello_profile == TlsHelloProfile::Chromium
                        && cfg.alpn.iter().any(|p| p == b"h2") => extension(m, id, |m| m.extend_from_slice(b"\0\x03\x02h2")),
                    EXT_STATUS_REQUEST => extension(m, id, |m| m.extend_from_slice(&[1, 0, 0, 0, 0])),
                    EXT_SIGNATURE_ALGORITHMS => extension(m, id, |m| {
                        let lead = (cfg.hello_profile == TlsHelloProfile::Chromium).then_some(signature_grease);
                        let schemes = offered_sig_schemes(cfg.hello_profile);
                        codes(m, 2, &lead.into_iter().chain(schemes.iter().copied()).collect::<Vec<_>>());
                    }),
                    EXT_ENCRYPTED_CLIENT_HELLO => if let Some(body) = ech {
                        extension(m, id, |m| m.extend_from_slice(body));
                    },
                    // An empty list names no anchor but still asks the server which ones it has.
                    EXT_TRUST_ANCHORS if cfg.hello_profile == TlsHelloProfile::Chromium => extension(m, id, |m| m.extend([0, 0])),
                    EXT_KEY_SHARE => extension(m, id, |m| prefixed(m, 2, |m| {
                        if prefix.is_none() || cfg.hello_profile == TlsHelloProfile::Safari {
                            m.extend_from_slice(&group_grease.to_be_bytes());
                            m.extend_from_slice(&[0, 1, 0]);
                        }
                        if let Some(key) = hybrid {
                            m.extend_from_slice(&GROUP_X25519MLKEM768.to_be_bytes());
                            prefixed(m, 2, |m| m.extend_from_slice(key));
                        }
                        m.extend_from_slice(&group.to_be_bytes());
                        prefixed(m, 2, |m| m.extend_from_slice(public_share));
                    })),
                    EXT_PSK_KEY_EXCHANGE_MODES => extension(m, id, |m| m.extend_from_slice(&[1, 1])),
                    EXT_SUPPORTED_VERSIONS => extension(m, id, |m| {
                        let versions = [version_grease, 0x0304, 0x0303];
                        codes(m, 1, &versions[..if cfg.allow_tls12 { 3 } else { 2 }]);
                    }),
                    EXT_COMPRESS_CERTIFICATE if cfg.cert_decompressor.is_some() && !cfg.cert_compress_algs.is_empty() => {
                        extension(m, id, |m| codes(m, 1, &cfg.cert_compress_algs));
                    }
                    EXT_COOKIE => {
                        if let Some(cookie) = cookie { extension(m, id, |m| prefixed(m, 2, |m| m.extend_from_slice(cookie))); }
                    }
                    _ => {}
                }
            }
            extension(m, ext2, |m| m.push(0));
            let unpadded = m.len() + psk.len();
            if (256..=511).contains(&unpadded) {
                let n = 512usize.saturating_sub(unpadded + 4);
                extension(m, EXT_PADDING, |m| m.resize(m.len() + n, 0));
            }
            m.extend_from_slice(&psk);
        });
    });
    if let Some(ticket) = &cfg.resumption_ticket { fill_psk_binder(&mut ch, ticket, prefix); }
    ch
}

pub(super) fn parse_certificate_chain(body: &[u8], tls13: bool) -> Result<Vec<Vec<u8>>, TlsError> {
    let mut r = Reader(body);
    if tls13 && !r.vec8()?.is_empty() { return Err(TlsError::IllegalParameter); }
    let mut entries = Reader(r.vec24()?);
    r.end()?;
    let mut chain = Vec::new();
    while !entries.done() {
        let cert = entries.vec24()?;
        if cert.is_empty() { return Err(TlsError::DecodeError); }
        if tls13 { entries.vec16()?; }
        chain.push(cert.to_vec());
    }
    if chain.is_empty() { return Err(TlsError::DecodeError); }
    Ok(chain)
}

/// Decode the body of a wire CompressedCertificate. The transcript still uses the original message.
pub fn decompress_certificate(body: &[u8], cfg: &TlsClientConfig, max_len: usize) -> Result<Vec<u8>, TlsError> {
    let decode = cfg.cert_decompressor.filter(|_| !cfg.cert_compress_algs.is_empty()).ok_or(TlsError::UnexpectedMessage)?;
    let mut r = Reader(body);
    let alg = r.u16()?;
    let len = r.u24()?;
    let compressed = r.vec24()?;
    r.end()?;
    if compressed.is_empty() { return Err(TlsError::DecodeError); }
    if !cfg.cert_compress_algs.contains(&alg) { return Err(TlsError::IllegalParameter); }
    if len == 0 || len > max_len { return Err(TlsError::DecodeError); }
    decode(alg, compressed, len).filter(|out| out.len() == len).ok_or(TlsError::BadCertificate)
}

impl TlsConn {
    pub(super) fn client_hello(&mut self, group: u16, cookie: Option<&[u8]>) -> Vec<u8> {
        // The second secret seed is independent of the standalone X25519 share.
        // A P-curve retry replaces the hybrid offer and discards its decapsulation key.
        let hybrid = if !self.retried && self.client_cfg.hello_profile == TlsHelloProfile::Chromium {
            let (pending, share) = X25519MlKem768::offer(&self.eph_p256);
            self.hybrid = Some(pending);
            Some(share)
        } else {
            self.hybrid = None;
            None
        };
        let ech = (self.client_cfg.hello_profile == TlsHelloProfile::Chromium).then(|| ech_grease(&self.eph_p256));
        hello::build_client_hello(&self.random, &self.session_id, &self.client_cfg, group, &self.public_share(group),
            hybrid.as_deref(), ech.as_deref(), cookie, self.retried.then_some(&self.transcript))
    }

    pub(super) fn client_on_server_hello(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        let mut r = Reader(&msg[4..]);
        let legacy_version = r.u16()?;
        let random: [u8; 32] = r.take(32)?.try_into().unwrap();
        if legacy_version != 0x0303 {
            if legacy_version < 0x0303 { tls12::check_downgrade(&random)?; }
            return Err(TlsError::ProtocolVersion);
        }
        let session_id = r.vec8()?;
        let suite = r.u16()?;
        let compression = r.u8()?;
        let extensions = if r.done() { &[][..] } else { r.vec16()? };
        let mut exts = Reader(extensions);
        r.end()?;
        let (mut version, mut share, mut cookie, mut identity) = (None, None, None, None);
        while !exts.done() {
            let kind = exts.u16()?;
            let mut data = Reader(exts.vec16()?);
            match kind {
                EXT_SUPPORTED_VERSIONS if version.is_none() => version = Some(data.u16()?),
                EXT_KEY_SHARE if share.is_none() => {
                    share = Some(data.0);
                    continue;
                }
                EXT_COOKIE if cookie.is_none() => cookie = Some(data.vec16()?.to_vec()),
                EXT_PRE_SHARED_KEY if identity.is_none() => identity = Some(data.u16()?),
                EXT_PRE_SHARED_KEY | EXT_KEY_SHARE | EXT_SUPPORTED_VERSIONS | EXT_COOKIE => return Err(TlsError::IllegalParameter),
                _ => continue,
            }
            data.end()?;
        }
        if compression != 0 || session_id.len() > 32 {
            return Err(TlsError::IllegalParameter);
        }
        if version != Some(0x0304) {
            tls12::check_downgrade(&random)?;
            if !self.client_cfg.allow_tls12 || !matches!(version, None | Some(0x0303)) {
                return Err(TlsError::ProtocolVersion);
            }
            if self.retried || random == HRR_RANDOM || !self.client_cfg.offered_suites().contains(&suite) {
                return Err(TlsError::IllegalParameter);
            }
            return self.client12_on_server_hello(msg, random, suite, extensions);
        }
        let chosen_suite = TlsCipherSuite::from_u16(suite).ok_or(TlsError::IllegalParameter)?;
        if session_id != self.session_id.as_slice() {
            return Err(TlsError::IllegalParameter);
        }
        if self.retried && chosen_suite != self.suite {
            return Err(TlsError::IllegalParameter);
        }
        self.suite = chosen_suite;
        let mut share = Reader(share.ok_or(TlsError::IllegalParameter)?);
        let group = share.u16().map_err(|_| TlsError::IllegalParameter)?;
        if random == HRR_RANDOM {
            // A HelloRetryRequest: the server wants a share for another group.
            if !share.done() || identity.is_some() || self.retried || group == self.group
                || !matches!(group, GROUP_X25519 | GROUP_P256 | GROUP_P384) {
                return Err(TlsError::IllegalParameter);
            }
            self.client_cfg.resumption_ticket = self.client_cfg.resumption_ticket.take()
                .filter(|t| t.suite.hash_len() == chosen_suite.hash_len());
            self.retried = true;
            self.group = group;
            self.transcript.reset_for_hrr(chosen_suite);
            self.transcript.update(msg);
            let hello = self.client_hello(group, cookie.as_deref());
            self.transcript.update(&hello);
            plain_record(&mut self.tx, CT_HANDSHAKE, 0x0303, &hello);
            return Ok(());
        }
        let key = share.vec16().map_err(|_| TlsError::IllegalParameter)?;
        if !share.done() || cookie.is_some() {
            return Err(TlsError::IllegalParameter);
        }
        let offered = self.client_cfg.resumption_ticket.take();
        let psk = match (identity, offered) {
            (Some(0), Some(t)) if t.suite.hash_len() == chosen_suite.hash_len() => Some(t.psk),
            (Some(_), _) => return Err(TlsError::IllegalParameter),
            (None, _) => None,
        };
        self.resumed = psk.is_some();
        self.transcript.select_suite(chosen_suite);
        self.peer_random = random;
        self.transcript.update(msg);
        let hybrid = self.hybrid.take();
        let shared = match group {
            GROUP_X25519MLKEM768 => hybrid.ok_or(TlsError::IllegalParameter)?.finish(key)?,
            _ if group == self.group => self.key_exchange(group, key)?,
            _ => return Err(TlsError::IllegalParameter),
        };
        self.group = group;
        self.hs_secret = self.derive_handshake_secrets(&shared, psk);
        self.key_change_aligned()?;
        self.read = Some(Protect::tls13(self.suite, &self.hs_secrets.1));
        // RFC 8446 §6: from here an alert (a certificate this client refuses) goes out under the
        // client handshake key, which the server now reads with.
        self.write = Some(Protect::tls13(self.suite, &self.hs_secrets.0));
        self.version = Some(NegotiatedVersion::Tls13);
        self.state = State::ClientWaitEncryptedExtensions;
        Ok(())
    }

    pub(super) fn parse_client_hello(body: &[u8]) -> Result<ClientHello, TlsError> {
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
        let mut hello = ClientHello { legacy_version, random, session_id, suites, versions: Vec::new(), groups: Vec::new(), shares: Vec::new(), sig_algs: Vec::new(), ems: false, renegotiation: false, point_formats: false, alpn: Vec::new(),
            h2_alps: None,
            #[cfg(test)] psk: None,
            #[cfg(test)] psk_dhe: false,
        };
        hello.renegotiation = hello.suites.contains(&SCSV_RENEGOTIATION);
        if r.done() {
            return Ok(hello);
        }
        let mut exts = Reader(r.vec16()?);
        r.end()?;
        while !exts.done() {
            let kind = exts.u16()?;
            let data = exts.vec16()?;
            if kind == EXT_PRE_SHARED_KEY && !exts.done() { return Err(TlsError::IllegalParameter); }
            let mut d = Reader(data);
            match kind {
                #[cfg(test)]
                EXT_PRE_SHARED_KEY => hello.psk = Some(data.to_vec()),
                #[cfg(test)]
                EXT_PSK_KEY_EXCHANGE_MODES => { hello.psk_dhe = d.vec8()?.contains(&1); d.end()?; }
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
                EXT_ALPN | EXT_APPLICATION_SETTINGS_NEW | EXT_APPLICATION_SETTINGS_OLD => {
                    let mut list = Reader(d.vec16()?);
                    d.end()?;
                    if list.done() { return Err(TlsError::DecodeError); }
                    while !list.done() {
                        let protocol = list.vec8()?;
                        if protocol.is_empty() { return Err(TlsError::DecodeError); }
                        if kind == EXT_ALPN {
                            hello.alpn.push(protocol.to_vec());
                        } else if protocol == b"h2" && (hello.h2_alps.is_none() || kind == EXT_APPLICATION_SETTINGS_NEW) {
                            hello.h2_alps = Some(kind);
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(hello)
    }

    pub(super) fn server_on_client_hello(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        let hello = TlsConn::parse_client_hello(&msg[4..])?;
        if hello.versions.contains(&0x0304) {
            let suite = self.prefer_suite.into_iter()
                .chain([TlsCipherSuite::Aes128GcmSha256, TlsCipherSuite::Aes256GcmSha384, TlsCipherSuite::ChaCha20Poly1305Sha256])
                .find(|&s| hello.suites.contains(&(s as u16)));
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
        let preference = self.prefer_group.into_iter().chain([GROUP_X25519MLKEM768, GROUP_X25519, GROUP_P256, GROUP_P384]);
        let group = preference.into_iter().find(|g| hello.groups.contains(g)).ok_or(TlsError::HandshakeFailure)?;
        let share = hello.shares.iter().find(|(g, _)| *g == group).map(|(_, key)| key.as_slice());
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
        #[cfg(test)]
        let psk = match (&self.server_ticket, &hello.psk) {
            (Some(t), Some(data)) if hello.psk_dhe && t.suite.hash_len() == suite.hash_len()
                && verify_psk_offer(t, self.retried.then_some(&self.transcript), msg, data)? => Some(t.psk),
            _ => None,
        };
        #[cfg(not(test))]
        let psk = None;
        self.resumed = psk.is_some();
        self.transcript.select_suite(suite);
        self.group = group;
        self.peer_random = hello.random;
        self.version = Some(NegotiatedVersion::Tls13);
        self.transcript.update(msg);
        let (public, shared) = if group == GROUP_X25519MLKEM768 {
            X25519MlKem768::accept(&self.eph_p256, share)?
        } else {
            (self.public_share(group), self.key_exchange(group, share)?)
        };
        let random = self.random;
        let sh = self.server_hello(&random, &hello.session_id, |m| {
            m.extend_from_slice(&group.to_be_bytes());
            prefixed(m, 2, |m| m.extend_from_slice(&public));
        });
        self.transcript.update(&sh);
        plain_record(&mut self.tx, CT_HANDSHAKE, 0x0303, &sh);
        let hs = self.derive_handshake_secrets(&shared, psk);
        self.key_change_aligned()?;
        self.write = Some(Protect::tls13(self.suite, &self.hs_secrets.1));
        self.read = Some(Protect::tls13(self.suite, &self.hs_secrets.0));

        // RFC 7301 §3.2: the server's most preferred protocol the client offered.
        self.negotiated_alpn = self.server_alpn.iter().find(|p| hello.alpn.contains(p)).cloned();
        let alpn = self.negotiated_alpn.clone();
        self.alps_code = hello.h2_alps.filter(|_| alpn.as_deref() == Some(b"h2") && self.server_h2_settings.is_some());
        let ee = handshake(HS_ENCRYPTED_EXTENSIONS, |m| {
            prefixed(m, 2, |m| {
                if let Some(proto) = &alpn {
                    extension(m, EXT_ALPN, |m| prefixed(m, 2, |m| prefixed(m, 1, |m| m.extend_from_slice(proto))));
                }
                if let (Some(code), Some(settings)) = (self.alps_code, &self.server_h2_settings) {
                    extension(m, code, |m| m.extend_from_slice(settings));
                }
            })
        });
        self.transcript.update(&ee);
        let mut flight = ee;
        if !self.resumed {
            let cfg = self.server_cfg.as_ref().ok_or(TlsError::InternalError)?;
            let cert = self.server_certificate(true)?;
            self.transcript.update(&cert);
            let d: &[u8; 32] = cfg.key_x963[65..].try_into().unwrap();
            let cv_content = tls13_verify::certificate_verify_content(self.transcript_hash().as_slice());
            let sig = crypto::p256_sign_rfc6979(d, &cv_content).ok_or(TlsError::InternalError)?;
            let cv = handshake(HS_CERTIFICATE_VERIFY, |m| {
                m.extend_from_slice(&SIG_ECDSA_P256_SHA256.to_be_bytes());
                prefixed(m, 2, |m| m.extend_from_slice(&crypto::ecdsa_der_from_raw(&sig)));
            });
            self.transcript.update(&cv);
            flight.extend(cert);
            flight.extend(cv);
        }
        let verify = self.suite.finished_mac(&self.hs_secrets.1, &self.transcript_hash());
        let fin = handshake(HS_FINISHED, |m| m.extend_from_slice(verify.as_slice()));
        self.transcript.update(&fin);
        flight.extend(fin);
        self.send_handshake(&flight)?;
        self.derive_application_secrets(&hs);
        self.write_secret = self.ap_secrets.1;
        self.write = Some(Protect::tls13(self.suite, &self.write_secret));
        self.state = if self.alps_code.is_some() { State::ServerWaitEncryptedExtensions } else { State::ServerWaitFinished };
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
                if self.resumed { extension(m, EXT_PRE_SHARED_KEY, |m| m.extend([0, 0])); }
            });
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{plain_record, TlsConn, CT_HANDSHAKE, HS_SERVER_HELLO};

    fn extensions(hello: &[u8]) -> Vec<(u16, &[u8])> {
        let mut r = Reader(&hello[4..]);
        r.take(34).unwrap();
        r.vec8().unwrap();
        r.vec16().unwrap();
        r.vec8().unwrap();
        let mut list = Reader(r.vec16().unwrap());
        r.end().unwrap();
        let mut result = Vec::new();
        while !list.done() { result.push((list.u16().unwrap(), list.vec16().unwrap())); }
        result
    }

    #[test]
    fn chromium_offers_distinct_shares_and_h2_alps_only() {
        for (profile, protocol) in [
            (TlsHelloProfile::Chromium, b"h2".as_slice()),
            (TlsHelloProfile::Chromium, b"http/1.1"),
            (TlsHelloProfile::Safari, b"h2"),
        ] {
            let mut cfg = TlsClientConfig::insecure(None);
            cfg.hello_profile = profile;
            cfg.alpn = vec![protocol.to_vec()];
            let conn = TlsConn::new_client(cfg, [1; 32], [2; 32], [3; 32]).unwrap();
            let hello = TlsConn::parse_client_hello(&conn.tx[9..]).unwrap();
            let exts = extensions(&conn.tx[5..]);
            let alps = exts.iter().find(|e| e.0 == EXT_APPLICATION_SETTINGS_NEW).map(|e| e.1);
            assert!(!exts.iter().any(|e| e.0 == EXT_APPLICATION_SETTINGS_OLD));
            assert_eq!(alps, (profile == TlsHelloProfile::Chromium && protocol == b"h2").then_some(b"\0\x03\x02h2".as_slice()));
            assert!(is_grease(hello.groups[0]));
            assert_eq!(hello.shares[0], (hello.groups[0], vec![0]));
            if profile == TlsHelloProfile::Chromium {
                assert_eq!(&hello.groups[1..], &[0x11ec, 29, 23, 24]);
                assert_eq!(hello.shares.len(), 3);
                assert_eq!((hello.shares[1].0, hello.shares[1].1.len()), (0x11ec, 1216));
                assert_ne!(&hello.shares[1].1[1184..], &hello.shares[2].1);
            } else {
                assert_eq!(&hello.groups[1..], &[29, 23, 24]);
                assert_eq!(hello.shares.len(), 2);
            }
            assert_eq!(hello.shares.last(), Some(&(29, crypto::x25519_public(&[2; 32]).to_vec())));
        }
    }

    #[test]
    fn chromium_offers_the_extensions_chrome_does_and_one_ech_body_per_connection() {
        let mut cfg = TlsClientConfig::insecure(Some("example.test".into()));
        cfg.hello_profile = TlsHelloProfile::Chromium;
        cfg.alpn = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        cfg.cert_compress_algs = vec![2];
        cfg.cert_decompressor = Some(|_, _, _| None);
        let mut lengths = Vec::new();
        for seed in 0..16 {
            let mut conn = TlsConn::new_client(cfg.clone(), [seed; 32], [2; 32], [seed; 32]).unwrap();
            let msg = conn.tx[5..].to_vec();
            let exts = extensions(&msg);
            let mut ids: Vec<u16> = exts[1..exts.len() - 1].iter().map(|e| e.0).collect();
            ids.sort();
            assert_eq!(ids, [0, 5, 10, 11, 13, 16, 18, 23, 27, 35, 43, 45, 51, 0x44cd, 0xca34, 0xfe0d, 0xff01]);
            let body = |exts: &[(u16, &[u8])], id| exts.iter().find(|e| e.0 == id).unwrap().1.to_vec();
            assert_eq!(body(&exts, EXT_TRUST_ANCHORS), [0, 0]);
            let schemes = TlsConn::parse_client_hello(&msg[4..]).unwrap().sig_algs;
            assert!(is_grease(schemes[0]));
            assert_eq!(schemes[1..], [0x0904, 0x0905, 0x0906, 0x0403, 0x0804, 0x0401, 0x0503, 0x0805, 0x0501, 0x0806, 0x0601]);
            let ech = body(&exts, EXT_ENCRYPTED_CLIENT_HELLO);
            assert_eq!((&ech[..5], &ech[6..8]), (&[0, 0, 1, 0, 1][..], &[0, 32][..]));
            assert_eq!(ech.len(), 42 + usize::from(u16::from_be_bytes([ech[40], ech[41]])));
            lengths.push(ech.len());
            conn.retried = true;
            let retried = conn.client_hello(GROUP_P256, None);
            assert_eq!(body(&extensions(&retried), EXT_ENCRYPTED_CLIENT_HELLO), ech, "a retried hello repeats it");
        }
        lengths.sort();
        lengths.dedup();
        assert_eq!(lengths, [186, 218, 250, 282]);
    }

    #[test]
    fn alps_legacy_code_and_alpn_binding() {
        let ee = |proto: &[u8], codes: &[u16]| handshake(HS_ENCRYPTED_EXTENSIONS, |m| {
            prefixed(m, 2, |m| {
                for code in codes { extension(m, *code, |m| m.extend([1, 2, 3])); }
                extension(m, EXT_ALPN, |m| prefixed(m, 2, |m| prefixed(m, 1, |m| m.extend(proto))));
            });
        });
        let receive = |msg: &[u8]| {
            let mut client = TlsConn::new(true, [1; 32], [2; 32], [3; 32]);
            client.state = State::ClientWaitEncryptedExtensions;
            client.client_cfg.hello_profile = TlsHelloProfile::Chromium;
            client.client_cfg.alpn = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
            client.on_handshake(msg)?;
            Ok((client.alps_code, client.peer_settings))
        };
        assert_eq!(receive(&ee(b"h2", &[0x4469])), Ok((Some(0x4469), Some(vec![1, 2, 3]))));
        assert_eq!(receive(&ee(b"http/1.1", &[0x44cd])), Err(TlsError::IllegalParameter));
        assert_eq!(receive(&ee(b"h2", &[0x44cd, 0x4469])), Err(TlsError::IllegalParameter));
    }

    #[test]
    fn tls13_client_hello_grease_invariants_and_rfc7685_padding() {
        let mut cfg = TlsClientConfig::insecure(Some("localhost".into()));
        let hello = |cfg: &TlsClientConfig, seed| build_client_hello(&[seed; 32], &[1; 32], cfg, 29, &[7; 32], None, None, None, None);
        let compression = |cfg: &TlsClientConfig| {
            let msg = hello(cfg, 7);
            extensions(&msg).into_iter().find(|e| e.0 == EXT_COMPRESS_CERTIFICATE).map(|e| e.1.to_vec())
        };
        cfg.cert_compress_algs = vec![1, 2];
        assert_eq!(compression(&cfg), None, "no decoder installed");
        cfg.cert_decompressor = Some(|_, _, _| None);
        assert_eq!(compression(&cfg), Some(vec![4, 0, 1, 0, 2]));
        cfg.cert_compress_algs.clear();
        assert_eq!(compression(&cfg), None, "no algorithms enabled");
        let mut orders = Vec::new();
        for seed in 0..8 {
            cfg.hello_profile = TlsHelloProfile::Chromium;
            let msg = hello(&cfg, seed);
            let parsed = TlsConn::parse_client_hello(&msg[4..]).unwrap();
            let exts = extensions(&msg);
            let ids: Vec<_> = exts.iter().map(|(id, _)| *id).filter(|id| *id != EXT_PADDING).collect();
            for id in [parsed.suites[0], parsed.versions[0], parsed.groups[0], ids[0], *ids.last().unwrap()] {
                assert!(is_grease(id), "unexpected GREASE code {id:#x}");
            }
            assert_ne!(ids.first(), ids.last());
            assert_eq!(parsed.shares[0], (parsed.groups[0], vec![0]));
            assert_eq!(&parsed.versions[1..], &[0x0304, 0x0303]);
            assert_eq!(exts[0].1, &[] as &[u8]);
            assert_eq!(exts.iter().find(|e| e.0 == *ids.last().unwrap()).unwrap().1, [0]);
            orders.push(ids[1..ids.len() - 1].to_vec());
        }
        assert!(orders.windows(2).any(|p| p[0] != p[1]));
        cfg.hello_profile = TlsHelloProfile::Safari;
        let mut checked = Vec::new();
        for n in 1usize..=310 {
            cfg.alpn = vec![vec![b'a'; n.min(200)], vec![b'b'; n.saturating_sub(200) + 1]];
            let msg = build_client_hello(&[0; 32], &[], &cfg, 29, &[7; 32], None, None, None, None);
            let exts = extensions(&msg);
            let pad = exts.iter().find(|e| e.0 == EXT_PADDING);
            let unpadded = msg.len() - pad.map_or(0, |e| 4 + e.1.len());
            assert_eq!(pad.is_some(), (256..=511).contains(&unpadded));
            if let Some((_, bytes)) = pad {
                assert_eq!(exts.last().unwrap().0, EXT_PADDING);
                assert!(bytes.iter().all(|b| *b == 0));
                assert_eq!(msg.len(), 512.max(unpadded + 4));
                checked.push(unpadded);
            }
        }
        for n in [256, 508, 509, 510, 511] { assert!(checked.contains(&n), "padding boundary {n}"); }
    }

    #[test]
    fn tls13_compressed_certificate_alerts() {
        let mut cfg = TlsClientConfig::insecure(None);
        let bytes = [0, 1, 0, 0, 1, 0, 0, 1, 42];
        let decode = |body: &[u8], cfg: &TlsClientConfig| decompress_certificate(body, cfg, 256 << 10);
        assert_eq!(decode(&bytes, &cfg), Err(TlsError::UnexpectedMessage));
        cfg.cert_compress_algs = vec![1];
        assert_eq!(decode(&bytes, &cfg), Err(TlsError::UnexpectedMessage));
        cfg.cert_decompressor = Some(|_, bytes, _| Some(bytes.to_vec()));
        assert_eq!(decode(&bytes, &cfg), Ok(vec![42]));
        for n in 0..bytes.len() { assert_eq!(decode(&bytes[..n], &cfg), Err(TlsError::DecodeError)); }
        for (index, replacement, expected) in [
            (1, 2, TlsError::IllegalParameter), (4, 0, TlsError::DecodeError),
            (2, 4, TlsError::DecodeError), (4, 2, TlsError::BadCertificate),
        ] {
            let mut invalid = bytes;
            invalid[index] = replacement;
            assert_eq!(decode(&invalid, &cfg), Err(expected));
        }
        let mut extra = bytes.to_vec();
        extra.push(0);
        assert_eq!(decode(&extra, &cfg), Err(TlsError::DecodeError));
        cfg.cert_decompressor = Some(|_, _, _| None);
        assert_eq!(decode(&bytes, &cfg), Err(TlsError::BadCertificate));
    }

    #[test]
    fn stream_versions_and_ecdhe_aead_offers() {
        for profile in [TlsHelloProfile::Safari, TlsHelloProfile::Chromium] {
            for allow_tls12 in [true, false] {
                let mut cfg = TlsClientConfig::insecure(None);
                cfg.hello_profile = profile;
                cfg.allow_tls12 = allow_tls12;
                let conn = TlsConn::new_client(cfg, [1; 32], [2; 32], [3; 32]).unwrap();
                let hello = TlsConn::parse_client_hello(&conn.tx[9..]).unwrap();
                assert_eq!(&hello.suites[1..4], &[0x1301, 0x1302, 0x1303]);
                assert_eq!((hello.ems, hello.renegotiation, hello.point_formats), (allow_tls12, allow_tls12, allow_tls12));
                if allow_tls12 {
                    assert_eq!(&hello.versions[1..], &[0x0304, 0x0303]);
                    for suite in [0xc02b, 0xc02c, 0xc02f, 0xc030, 0xcca9, 0xcca8] {
                        assert!(hello.suites[4..].contains(&suite));
                    }
                } else {
                    assert_eq!(&hello.versions[1..], &[0x0304]);
                    assert_eq!(hello.suites.len(), 4);
                }
            }
        }
    }

    #[test]
    fn tls12_server_hello_checks_version_downgrade_and_extensions() {
        let receive = |allow, version: u16, suffix: &[u8; 8], suite: u16, compression, extensions: Option<&[u8]>| {
            let mut cfg = TlsClientConfig::insecure(None);
            cfg.allow_tls12 = allow;
            let mut conn = TlsConn::new_client(cfg, [1; 32], [2; 32], [3; 32]).unwrap();
            conn.tx.clear();
            let sh = handshake(HS_SERVER_HELLO, |m| {
                m.extend_from_slice(&version.to_be_bytes());
                m.extend_from_slice(&[0x42; 24]);
                m.extend_from_slice(suffix);
                m.push(0);
                m.extend_from_slice(&suite.to_be_bytes());
                m.push(compression);
                if let Some(exts) = extensions { prefixed(m, 2, |m| m.extend_from_slice(exts)); }
            });
            let mut record = Vec::new();
            plain_record(&mut record, CT_HANDSHAKE, 0x0303, &sh);
            let result = conn.feed_wire(&record);
            if result == Err(TlsError::IllegalParameter) { assert_eq!(conn.tx, [21, 3, 3, 0, 2, 2, 47]); }
            result.map(|_| conn.state)
        };
        let ok = &[0x42; 8];
        for exts in [None, Some(&[][..]), Some(&[0, 43, 0, 2, 3, 3][..])] {
            assert_eq!(receive(true, 0x303, ok, 0xc02b, 0, exts), Ok(State::Client12WaitCertificate));
            assert_eq!(receive(false, 0x303, ok, 0xc02b, 0, exts), Err(TlsError::ProtocolVersion));
            for marker in [b"DOWNGRD\x01", b"DOWNGRD\x00"] {
                assert_eq!(receive(true, 0x303, marker, 0xc02b, 0, exts), Err(TlsError::IllegalParameter));
            }
        }
        for old in [0x301, 0x302] {
            assert_eq!(receive(true, old, ok, 0xc02b, 0, None), Err(TlsError::ProtocolVersion));
        }
        for suite in [0x1301, 0xc013, 0x009c, 0xffff] {
            assert_eq!(receive(true, 0x303, ok, suite, 0, None), Err(TlsError::IllegalParameter));
        }
        assert_eq!(receive(true, 0x303, ok, 0xc02b, 1, None), Err(TlsError::IllegalParameter));
        for invalid in [
            &[0, 23, 0, 0, 0, 23, 0, 0][..], // duplicate EMS
            &[0xff, 1, 0, 2, 1, 1], // nonempty renegotiated_connection
            &[0, 16, 0, 5, 0, 3, 2, b'h', b'2'], // unsolicited ALPN
            &[0, 51, 0, 0], // TLS 1.3 key share
        ] {
            assert_eq!(receive(true, 0x303, ok, 0xc02b, 0, Some(invalid)), Err(TlsError::IllegalParameter));
        }
    }
}
