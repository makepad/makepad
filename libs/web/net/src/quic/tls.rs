//! The TLS 1.3 handshake of a QUIC connection (RFC 9001 §4): messages at the Initial (0),
//! Handshake (1) and 1-RTT (2) levels, packet keys installed per level.
//!
//! The key schedule is the negotiated suite's (SHA-256, or SHA-384 for AES-256-GCM): the
//! transcript hashes both until the ServerHello picks one. The client takes any
//! EncryptedExtensions besides the two QUIC needs (ALPN `h3`, transport parameters).
#![forbid(unsafe_code)]
use super::wire::take;
use super::{
    crypto::{PacketKeys, Suite},
    invalid,
    params::TransportParams,
    tls_hello::*,
    Result,
};
use makepad_network::os_random;
use makepad_os_net::{
    crypto::*,
    tls13::{ech_grease, parse_new_session_ticket, TlsClientConfig, TlsError, TlsHelloProfile, TlsServerConfig,
        TlsSessionTicket, X25519MlKem768, EXT_APPLICATION_SETTINGS_NEW, GROUP_X25519MLKEM768},
    tls13_verify::{
        certificate_verify_content, verify_certificate_verify, verify_server_chain, HashBuf, TranscriptHash,
    },
    x509::parse_cert,
};

enum Role {
    Client(TlsClientConfig),
    Server(TlsServerConfig),
}
#[derive(PartialEq)]
enum Stage {
    Hello,
    Extensions,
    Certificate,
    Verify,
    Finished,
    Complete,
}
pub(super) struct Tls {
    role: Role,
    stage: Stage,
    suite: Suite,
    random: [u8; 32],
    eph_x25519: [u8; 32],
    hybrid: Option<X25519MlKem768>,
    eph_p256: [u8; 32],
    eph_p384: [u8; 48],
    group: u16,
    retried: bool,
    /// The server took part in ALPS, so the client's settings go out ahead of its Finished.
    alps: bool,
    #[cfg(test)]
    pub(super) prefer_group: Option<u16>,
    local_parameters: Vec<u8>,
    transcript: TranscriptHash,
    master: HashBuf,
    resumption_master: HashBuf,
    pub(super) resumed: bool,
    pub(super) received_tickets: Vec<TlsSessionTicket>,
    #[cfg(test)]
    pub(super) server_ticket: Option<TlsSessionTicket>,
    handshake: [HashBuf; 2],
    leaf: Vec<u8>,
    pub writes: Vec<(usize, Vec<u8>)>,
    pub keys: Vec<(usize, PacketKeys, PacketKeys)>,
    pub peer: Option<TransportParams>,
    /// Test hooks: a server's suite in place of the client's first choice, and whole extensions
    /// added to its EncryptedExtensions.
    #[cfg(test)]
    pub(super) force_suite: Option<Suite>,
    #[cfg(test)]
    extra_extensions: Vec<u8>,
}
impl Tls {
    fn new(role: Role, params: Vec<u8>) -> Result<Self> {
        let mut random = [0; 32];
        let mut eph_x25519 = [0; 32];
        let mut seed = [0; 32];
        os_random(&mut random)?;
        os_random(&mut eph_x25519)?;
        os_random(&mut seed)?;
        let eph_p256 = p256_secret_from(|d| { *d = seed; seed = sha256(&seed); });
        let mut eph_p384 = makepad_os_net::hash_ext::sha384(&[b"mkp-p384-eph".as_slice(), &eph_p256].concat());
        while makepad_os_net::p384::p384_public_from_secret(&eph_p384).is_none() {
            eph_p384 = makepad_os_net::hash_ext::sha384(&eph_p384);
        }
        Ok(Self {
            role,
            stage: Stage::Hello,
            suite: Suite::Aes128,
            random, eph_x25519, hybrid: None, eph_p256, eph_p384, group: 29, retried: false, alps: false,
            #[cfg(test)]
            prefer_group: None,
            local_parameters: params,
            transcript: TranscriptHash::new(),
            master: HashBuf::zero(0),
            resumption_master: HashBuf::zero(0),
            resumed: false,
            received_tickets: Vec::new(),
            #[cfg(test)]
            server_ticket: None,
            handshake: [HashBuf::zero(0); 2],
            leaf: Vec::new(),
            writes: Vec::new(),
            keys: Vec::new(),
            peer: None,
            #[cfg(test)]
            force_suite: None,
            #[cfg(test)]
            extra_extensions: Vec::new(),
        })
    }
    pub fn client(mut cfg: TlsClientConfig, params: Vec<u8>) -> Result<Self> {
        cfg.resumption_ticket = cfg.resumption_ticket.filter(|t| t.usable() && t.alpn.as_deref() == Some(b"h3"));
        let mut tls = Self::new(Role::Client(cfg), params)?;
        tls.send_client_hello(None)?;
        Ok(tls)
    }
    pub fn server(cfg: TlsServerConfig, params: Vec<u8>) -> Result<Self> {
        Self::new(Role::Server(cfg), params)
    }
    pub fn suite(&self) -> Suite { self.suite }
    /// A client that has the shape of Chromium's on the wire.
    pub fn chromium(&self) -> bool {
        matches!(&self.role, Role::Client(cfg) if cfg.hello_profile == TlsHelloProfile::Chromium)
    }

    #[cfg(test)]
    pub(super) fn issue_test_ticket(&mut self) -> Result<TlsSessionTicket> {
        assert!(self.complete() && matches!(self.role, Role::Server(_)));
        let suite = self.suite.tls();
        let mut body = 600u32.to_be_bytes().to_vec();
        body.extend(42u32.to_be_bytes());
        push(&mut body, 1, &[7])?;
        push(&mut body, 2, b"quic ticket")?;
        body.extend([0, 0]);
        let mut message = vec![4];
        push(&mut message, 3, &body)?;
        self.writes.push((2, message));
        Ok(TlsSessionTicket {
            ticket: b"quic ticket".to_vec(),
            psk: makepad_os_net::tls13::derive_resumption_psk(&self.resumption_master, suite, &[7]),
            suite, age_add: 42, lifetime_secs: 600, received_at: std::time::Instant::now(), received_unix_ms: None, alpn: Some(b"h3".to_vec()),
        })
    }

    pub fn complete(&self) -> bool {
        self.stage == Stage::Complete
    }
    fn hash(&self) -> HashBuf {
        self.transcript.current_hash()
    }
    /// Commits the transcript to the hash of the suite just agreed.
    fn select(&mut self, suite: Suite) {
        self.suite = suite;
        self.transcript.select_suite(suite.tls());
    }
    fn send(&mut self, level: usize, kind: u8, body: &[u8]) -> Result<()> {
        let mut message = vec![kind];
        push(&mut message, 3, body)?;
        self.transcript.update(&message);
        self.writes.push((level, message));
        Ok(())
    }
    fn install(&mut self, level: usize, c: HashBuf, s: HashBuf) {
        let c = PacketKeys::from_traffic_secret(&c, self.suite);
        let s = PacketKeys::from_traffic_secret(&s, self.suite);
        self.keys.push(if matches!(self.role, Role::Client(_)) { (level, c, s) } else { (level, s, c) });
    }
    fn public_share(&self) -> Vec<u8> {
        match self.group {
            29 => x25519_public(&self.eph_x25519).to_vec(),
            23 => p256_public_from_secret(&self.eph_p256).expect("validated P-256 secret").to_vec(),
            24 => makepad_os_net::p384::p384_public_from_secret(&self.eph_p384).expect("validated P-384 secret").to_vec(),
            _ => unreachable!(),
        }
    }

    fn send_client_hello(&mut self, cookie: Option<&[u8]>) -> Result<()> {
        let Role::Client(cfg) = &self.role else { return Err(invalid("expected TLS client")); };
        let hybrid = if !self.retried && cfg.hello_profile == TlsHelloProfile::Chromium {
            let mut seed = [0; 32];
            os_random(&mut seed)?;
            let (offer, key) = X25519MlKem768::offer(&seed);
            self.hybrid = Some(offer);
            Some(key)
        } else { None };
        let ech = self.chromium().then(|| ech_grease(&self.eph_p256)).unwrap_or_default();
        let hello = client_hello(&self.random, self.group, &self.public_share(), hybrid.as_deref(), &ech, cfg, &self.local_parameters,
            cookie, self.retried.then_some(&self.transcript))?;
        self.transcript.update(&hello);
        self.writes.push((0, hello));
        Ok(())
    }

    fn shared_secret(&mut self, peer: &[u8]) -> Result<Vec<u8>> {
        let hybrid = self.hybrid.take();
        let shared = match self.group {
            GROUP_X25519MLKEM768 => hybrid.ok_or(TlsError::IllegalParameter)?.finish(peer)?,
            29 => {
                let key = x25519(&self.eph_x25519, peer.try_into().map_err(|_| invalid("invalid X25519 share"))?);
                if key == [0; 32] { return Err(TlsError::IllegalParameter.into()); }
                key.to_vec()
            }
            23 => p256_ecdh(&self.eph_p256, peer.try_into().map_err(|_| invalid("invalid P-256 share"))?)
                .ok_or(TlsError::IllegalParameter)?.to_vec(),
            24 => makepad_os_net::p384::p384_ecdh(&self.eph_p384, peer.try_into().map_err(|_| invalid("invalid P-384 share"))?)
                .ok_or(TlsError::IllegalParameter)?.to_vec(),
            _ => return Err(invalid("unsupported group")),
        };
        Ok(shared)
    }

    fn agreement(&mut self, shared: &[u8], psk: Option<HashBuf>) {
        self.eph_x25519.fill(0);
        self.eph_p256.fill(0);
        self.eph_p384.fill(0);
        let t = self.suite.tls();
        let zero = HashBuf::zero(t.hash_len());
        let empty = t.empty_hash();
        self.resumed = psk.is_some();
        let early = t.hkdf_extract(zero.as_slice(), psk.as_ref().map_or(zero.as_slice(), HashBuf::as_slice));
        let derived = t.derive_secret(&early, "derived", &empty);
        let hs = t.hkdf_extract(derived.as_slice(), shared);
        let h = self.hash();
        self.handshake = [t.derive_secret(&hs, "c hs traffic", &h), t.derive_secret(&hs, "s hs traffic", &h)];
        self.master = t.hkdf_extract(t.derive_secret(&hs, "derived", &empty).as_slice(), zero.as_slice());
        self.install(1, self.handshake[0], self.handshake[1]);
    }
    fn app_keys(&mut self) {
        let (t, h) = (self.suite.tls(), self.hash());
        self.install(2, t.derive_secret(&self.master, "c ap traffic", &h), t.derive_secret(&self.master, "s ap traffic", &h));
    }
    fn finished(&self, server: bool) -> HashBuf {
        self.suite.tls().finished_mac(&self.handshake[usize::from(server)], &self.hash())
    }
    pub fn receive(
        &mut self,
        level: usize,
        message: &[u8],
        scid: &[u8],
        original: &[u8],
        retry: Option<&[u8]>,
    ) -> Result<()> {
        let mut input = message;
        let kind = take(&mut input, 1)?[0];
        let mut b = list(&mut input, 3)?;
        if !input.is_empty() {
            return Err(invalid("trailing handshake bytes"));
        }
        match (&self.stage, &mut self.role, level, kind) {
            (Stage::Hello, Role::Server(cfg), 0, 1) => {
                let preference = self.retried.then_some(self.group);
                #[cfg(test)]
                let preference = preference.or(self.prefer_group);
                let hello = parse_hello(b, true, preference)?;
                #[cfg(test)]
                let hello = Hello { suite: self.force_suite.unwrap_or(hello.suite), ..hello };
                let cert = cfg.cert_der.clone();
                let key: [u8; 32] = cfg.key_x963[65..].try_into().unwrap();
                if self.retried && (self.suite != hello.suite || self.group != hello.group) {
                    return Err(invalid("inconsistent second ClientHello"));
                }
                #[cfg(test)]
                let psk = match (&self.server_ticket, hello.psk_offer) {
                    (Some(ticket), Some(data)) if ticket.suite.hash_len() == hello.suite.tls().hash_len()
                        && makepad_os_net::tls13::verify_psk_offer(ticket, self.retried.then_some(&self.transcript), message, data)?
                        => Some(ticket.psk),
                    _ => None,
                };
                #[cfg(not(test))]
                let psk = None;
                self.select(hello.suite);
                self.group = hello.group;
                let params = TransportParams::decode(hello.params.unwrap(), scid, None, None)?;
                self.transcript.update(message);
                let Some(peer_key) = hello.key else {
                    if self.retried { return Err(invalid("second ClientHello missing requested share")); }
                    self.retried = true;
                    self.transcript.reset_for_hrr(self.suite.tls());
                    let hrr = server_hello(&HRR_RANDOM, self.group, None, hello.session, self.suite, false)?;
                    return self.send(0, 2, &hrr);
                };
                self.peer = Some(params);
                let (response, shared) = if self.group == GROUP_X25519MLKEM768 {
                    let mut seed = [0; 32];
                    os_random(&mut seed)?;
                    X25519MlKem768::accept(&seed, peer_key)?
                } else {
                    (self.public_share(), self.shared_secret(peer_key)?)
                };
                let body = server_hello(&self.random, self.group, Some(&response), hello.session, self.suite, psk.is_some())?;
                self.send(0, 2, &body)?;
                self.agreement(&shared, psk);
                let mut exts = Vec::new();
                ext(&mut exts, 16, H3)?;
                ext(&mut exts, 57, &self.local_parameters)?;
                #[cfg(test)]
                exts.extend_from_slice(&self.extra_extensions);
                let mut body = Vec::new();
                push(&mut body, 2, &exts)?;
                self.send(1, 8, &body)?;
                if !self.resumed {
                    let mut entries = Vec::new();
                    push(&mut entries, 3, &cert)?;
                    entries.extend([0, 0]);
                    let mut body = vec![0];
                    push(&mut body, 3, &entries)?;
                    self.send(1, 11, &body)?;
                    let signature = p256_sign_rfc6979(&key, &certificate_verify_content(self.hash().as_slice()))
                        .ok_or_else(|| invalid("invalid signing key"))?;
                    let mut body = vec![4, 3];
                    push(&mut body, 2, &ecdsa_der_from_raw(&signature))?;
                    self.send(1, 15, &body)?;
                }
                let fin = self.finished(true);
                self.send(1, 20, fin.as_slice())?;
                self.app_keys();
                self.stage = Stage::Finished;
            }
            (Stage::Hello, Role::Client(cfg), 0, 2) => {
                let hello = parse_hello(b, false, None)?;
                if hello.is_hrr {
                    if self.retried || !matches!(hello.group, 23 | 24) {
                        return Err(invalid("invalid HelloRetryRequest"));
                    }
                    cfg.resumption_ticket = cfg.resumption_ticket.take()
                        .filter(|t| t.suite.hash_len() == hello.suite.tls().hash_len());
                    self.suite = hello.suite;
                    self.retried = true;
                    self.hybrid = None;
                    self.group = hello.group;
                    self.transcript.reset_for_hrr(self.suite.tls());
                    self.transcript.update(message);
                    return self.send_client_hello(hello.cookie);
                }
                if self.hybrid.is_some() && hello.group == GROUP_X25519MLKEM768 {
                    self.group = hello.group;
                }
                if self.retried && hello.suite != self.suite || hello.group != self.group {
                    return Err(TlsError::IllegalParameter.into());
                }
                let psk = match (hello.selected_identity, cfg.resumption_ticket.take()) {
                    (Some(0), Some(t)) if t.suite.hash_len() == hello.suite.tls().hash_len() => Some(t.psk),
                    (Some(_), _) => return Err(TlsError::IllegalParameter.into()),
                    (None, _) => None,
                };
                self.select(hello.suite);
                self.transcript.update(message);
                let shared = self.shared_secret(hello.key.ok_or(TlsError::IllegalParameter)?)?;
                self.agreement(&shared, psk);
                self.stage = Stage::Extensions;
            }
            (Stage::Extensions, Role::Client(cfg), 1, 8) => {
                let e = extensions(&mut b, false)?;
                // RFC 9001 §8: ALPN h3 and the transport parameters; a server may add others
                // (early_data, record_size_limit, ...), which this client does not use.
                if e.get(&16) != Some(&H3) || !e.contains_key(&57) {
                    return Err(invalid("invalid h3 EncryptedExtensions"));
                }
                let params = e.get(&57).ok_or_else(|| invalid("missing server transport parameters"))?;
                self.peer = Some(TransportParams::decode(params, scid, Some(original), retry)?);
                self.alps = cfg.hello_profile == TlsHelloProfile::Chromium && e.contains_key(&EXT_APPLICATION_SETTINGS_NEW);
                self.transcript.update(message);
                self.stage = if self.resumed { Stage::Finished } else { Stage::Certificate };
            }
            (Stage::Certificate, Role::Client(cfg), 1, 11 | 25) => {
                let decoded;
                if kind == 25 {
                    decoded = makepad_os_net::tls13::decompress_certificate(b, cfg, 256 << 10)?;
                    b = &decoded;
                }
                if !list(&mut b, 1)?.is_empty() {
                    return Err(invalid("nonempty certificate context"));
                }
                let mut entries = list(&mut b, 3)?;
                if !b.is_empty() {
                    return Err(invalid("trailing certificate data"));
                }
                let mut chain = Vec::new();
                while !entries.is_empty() {
                    chain.push(list(&mut entries, 3)?.to_vec());
                    list(&mut entries, 2)?;
                }
                verify_server_chain(&chain, cfg)?;
                if matches!(cfg.verify, makepad_os_net::tls13::TlsVerifyMode::WebPki { .. }) {
                    crate::tls_stream::trust::validate(&chain)?;
                }
                self.leaf = chain.remove(0);
                self.transcript.update(message);
                self.stage = Stage::Verify;
            }
            (Stage::Verify, Role::Client(_), 1, 15) => {
                let scheme = num(&mut b)?;
                let signature = list(&mut b, 2)?;
                if !b.is_empty() {
                    return Err(invalid("trailing CertificateVerify data"));
                }
                let leaf = parse_cert(&self.leaf).map_err(|_| invalid("invalid leaf certificate"))?;
                verify_certificate_verify(&leaf.pub_key, scheme, self.hash().as_slice(), signature)?;
                self.transcript.update(message);
                self.stage = Stage::Finished;
            }
            #[cfg(test)]
            (Stage::Finished, Role::Server(_), 1, 8) => {
                assert_eq!(b, [0, 4, 0x44, 0xcd, 0, 0]);
                self.alps = true;
                self.transcript.update(message);
            }
            (Stage::Finished, _, 1, 20) => {
                let client = matches!(self.role, Role::Client(_));
                if !constant_time_eq(b, self.finished(client).as_slice()) {
                    return Err(invalid("invalid TLS Finished"));
                }
                self.transcript.update(message);
                if client {
                    self.app_keys();
                    if self.alps {
                        // Chromium has no HTTP/3 settings to send this way.
                        let mut settings = Vec::new();
                        ext(&mut settings, EXT_APPLICATION_SETTINGS_NEW, &[])?;
                        let mut body = Vec::new();
                        push(&mut body, 2, &settings)?;
                        self.send(1, 8, &body)?;
                    }
                    let fin = self.finished(false);
                    self.send(1, 20, fin.as_slice())?;
                }
                self.resumption_master = self.suite.tls().derive_secret(&self.master, "res master", &self.hash());
                self.master = HashBuf::zero(0);
                self.handshake = [HashBuf::zero(0); 2];
                self.stage = Stage::Complete;
            }
            (Stage::Complete, Role::Client(_), 2, 4) => {
                parse_new_session_ticket(b, &self.resumption_master, self.suite.tls(), Some(b"h3".to_vec()),
                    std::time::Instant::now())?.queue(&mut self.received_tickets);
            }
            _ => return Err(invalid("unexpected TLS handshake message")),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quic_client_hello_includes_grease_p256_p384_and_browser_extensions() -> Result<()> {
        let key = p256_key_from_secret(&[7; 32]).unwrap();
        let cert = build_p256_x509_cert(&key, "localhost", None);
        let cfg = TlsServerConfig { key_x963: key, cert_der: cert.clone() };
        let p = TransportParams::browser();
        let grease = |v: u16| v & 0x0f0f == 0x0a0a && v >> 8 == v & 0xff;
        for (group, profile) in [(23, TlsHelloProfile::Safari), (24, TlsHelloProfile::Chromium),
            (29, TlsHelloProfile::Chromium), (GROUP_X25519MLKEM768, TlsHelloProfile::Chromium)] {
            let mut cc = TlsClientConfig::pinned(Some("localhost".into()), sha256(&cert));
            cc.hello_profile = profile;
            crate::tls_stream::apply_browser_tls_compress(&mut cc);
            let mut client = Tls::client(cc, p.encode_client(b"client", profile)?)?;
            let mut server = Tls::server(cfg.clone(), p.encode_server(b"server", b"original", None)?)?;
            server.prefer_group = Some(group);
            server.force_suite = Some(Suite::Aes256);
            let mut flights = Vec::new();
            for _ in 0..3 {
                for (level, m) in std::mem::take(&mut client.writes) {
                    if m[0] == 1 {
                        let mut b = &m[4..];
                        let random = take(&mut b, 34)?.to_vec();
                        assert!(list(&mut b, 1)?.is_empty());
                        // Chromium has no GREASE here, and an extension set of its own.
                        let chromium = profile == TlsHelloProfile::Chromium;
                        let mut suites = list(&mut b, 2)?;
                        assert!(chromium || grease(num(&mut suites)?));
                        assert_eq!(suites, [0x13, 1, 0x13, 2, 0x13, 3]);
                        assert_eq!(list(&mut b, 1)?, [0]);
                        let mut wire = b;
                        let mut exts = list(&mut wire, 2)?;
                        let mut ids = Vec::new();
                        while !exts.is_empty() { ids.push(num(&mut exts)?); list(&mut exts, 2)?; }
                        let e = extensions(&mut b, true)?;
                        let mut versions = &e[&43][1..];
                        let mut groups = &e[&10][2..];
                        let mut shares = &e[&51][2..];
                        if chromium {
                            let mut sorted = ids.clone();
                            sorted.sort();
                            assert_eq!(sorted, [0, 10, 13, 16, 27, 43, 45, 51, 57, 0x44cd, 0xca34, 0xfe0d]);
                            assert_eq!(e[&13], [0, 18, 4, 3, 8, 4, 4, 1, 5, 3, 8, 5, 5, 1, 8, 6, 6, 1, 2, 1]);
                            assert_eq!((e[&0x44cd], e[&0xca34]), (H3, &[0, 0][..]));
                            assert!(e[&0xfe0d].starts_with(&[0, 0, 1, 0, 1]));
                            assert_eq!(num(&mut groups)?, GROUP_X25519MLKEM768);
                        } else {
                            assert!(grease(ids[0]) && grease(*ids.last().unwrap()) && ids.first() != ids.last());
                            assert_eq!(e[&ids[0]], &[] as &[u8]);
                            assert_eq!(e[ids.last().unwrap()], [0]);
                            assert_eq!(e[&5], [1, 0, 0, 0, 0]);
                            assert!(e[&18].is_empty() && e[&35].is_empty());
                            assert_eq!(e[&13], [0, 16, 4, 3, 8, 4, 4, 1, 5, 3, 8, 5, 5, 1, 8, 6, 6, 1]);
                            assert!(grease(num(&mut versions)?));
                            let g = num(&mut groups)?;
                            assert!(grease(g));
                            assert_eq!(num(&mut shares)?, g);
                            assert_eq!(list(&mut shares, 2)?, [0]);
                        }
                        assert_eq!(e[&27], [2, 0, if chromium { 2 } else { 1 }]);
                        assert_eq!(versions, [3, 4]);
                        assert_eq!(groups, [0, 29, 0, 23, 0, 24]);
                        let hybrid = if chromium && flights.is_empty() {
                            assert_eq!(num(&mut shares)?, GROUP_X25519MLKEM768);
                            let hybrid = list(&mut shares, 2)?;
                            assert_eq!(hybrid.len(), 1216);
                            Some(&hybrid[1184..])
                        } else { None };
                        assert_eq!(num(&mut shares)?, if flights.is_empty() { 29 } else { group });
                        let key = list(&mut shares, 2)?;
                        assert_ne!(hybrid, Some(key));
                        assert!(shares.is_empty());
                        flights.push((random, ids));
                    }
                    server.receive(level, &m, b"client", b"original", None)?;
                }
                for (level, m) in std::mem::take(&mut server.writes) {
                    client.receive(level, &m, b"server", b"original", None)?;
                }
            }
            if matches!(group, 23 | 24) {
                assert_eq!(flights.len(), 2);
                assert_eq!(flights[0], flights[1], "HRR retains random, GREASE and extension order");
            } else {
                assert_eq!(flights.len(), 1);
            }
            assert!(client.complete() && server.complete());
            assert_eq!((client.group, server.group), (group, group));
        }
        Ok(())
    }

    #[test]
    fn chromium_answers_alps_before_its_finished() -> Result<()> {
        let key = p256_key_from_secret(&[7; 32]).unwrap();
        let cert = build_p256_x509_cert(&key, "localhost", None);
        let p = TransportParams::browser();
        for profile in [TlsHelloProfile::Chromium, TlsHelloProfile::Safari] {
            let mut cc = TlsClientConfig::pinned(Some("localhost".into()), sha256(&cert));
            cc.hello_profile = profile;
            let mut client = Tls::client(cc, p.encode_client(b"client", profile)?)?;
            let cfg = TlsServerConfig { key_x963: key, cert_der: cert.clone() };
            let mut server = Tls::server(cfg, p.encode_server(b"server", b"original", None)?)?;
            if profile == TlsHelloProfile::Chromium {
                // An HTTP/3 SETTINGS frame, which the control stream repeats.
                ext(&mut server.extra_extensions, EXT_APPLICATION_SETTINGS_NEW, &[4, 2, 1, 0])?;
            }
            for _ in 0..2 {
                for (level, m) in std::mem::take(&mut client.writes) { server.receive(level, &m, b"client", b"original", None)?; }
                for (level, m) in std::mem::take(&mut server.writes) { client.receive(level, &m, b"server", b"original", None)?; }
            }
            assert!(client.complete() && server.complete());
            assert_eq!(server.alps, profile == TlsHelloProfile::Chromium);
        }
        Ok(())
    }

    /// A client against a server that picks TLS_AES_256_GCM_SHA384 and adds early_data (42)
    /// and record_size_limit (28) to its EncryptedExtensions.
    #[test]
    fn quic_tls_accepts_extra_encrypted_extensions_and_aes256() -> Result<()> {
        let key = p256_key_from_secret(&[5; 32]).unwrap();
        let cert = build_p256_x509_cert(&key, "localhost", None);
        let client_cfg = TlsClientConfig::pinned(Some("localhost".into()), sha256(&cert));
        let (cid, sid, original) = (&b"client"[..], &b"server"[..], &b"original"[..]);
        let params = TransportParams::default();
        let mut client = Tls::client(client_cfg, params.encode_client(cid, TlsHelloProfile::Safari)?)?;
        let hello = &client.writes[0].1;
        assert_eq!(&hello[39..41], &[0, 8]);
        assert_eq!(hello[41] & 15, 10);
        assert_eq!(hello[42], hello[41]);
        assert_eq!(&hello[43..49], &[0x13, 1, 0x13, 2, 0x13, 3]);
        assert!(hello.windows(6).any(|w| w == [0, 45, 0, 2, 1, 1]), "psk_key_exchange_modes psk_dhe_ke");
        let mut server = Tls::server(TlsServerConfig { cert_der: cert, key_x963: key }, params.encode_server(sid, original, None)?)?;
        server.force_suite = Some(Suite::Aes256);
        ext(&mut server.extra_extensions, 42, &[])?;
        ext(&mut server.extra_extensions, 28, &[0x40, 0x01])?;
        for _ in 0..3 {
            for (level, m) in std::mem::take(&mut client.writes) {
                server.receive(level, &m, cid, original, None)?;
            }
            for (level, m) in std::mem::take(&mut server.writes) {
                client.receive(level, &m, sid, original, None)?;
            }
        }
        assert!(client.complete() && server.complete(), "handshake completes");
        assert_eq!((client.suite, server.suite), (Suite::Aes256, Suite::Aes256));
        assert_eq!(client.hash().as_slice().len(), 48, "SHA-384 transcript");
        // The 1-RTT keys agree: what the client seals the server opens, and the reverse.
        let (c, s) = (client.keys.last().unwrap(), server.keys.last().unwrap());
        assert_eq!((c.0, s.0), (2, 2));
        for (tx, rx) in [(&c.1, &s.2), (&s.1, &c.2)] {
            let packet = tx.seal(vec![0x40, 1, 2, 3, 7], 7, b"aes-256 1-RTT")?;
            assert_eq!(rx.open(&packet, 4, 7)?.2, b"aes-256 1-RTT");
        }
        Ok(())
    }
}
