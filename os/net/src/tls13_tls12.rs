//! TLS 1.2 ECDHE-AEAD handshakes for stream clients and servers.
#![forbid(unsafe_code)]

use super::*;
use hello::{EXT_SERVER_NAME, EXT_SESSION_TICKET, EXT_SIGNED_CERTIFICATE_TIMESTAMP, EXT_STATUS_REQUEST, EXT_SUPPORTED_VERSIONS};

pub(super) const HS_CERTIFICATE_STATUS: u8 = 22;

#[derive(Clone, Copy, Default, PartialEq)]
enum Authentication {
    #[default]
    Ecdsa,
    Rsa,
}

// The TLS 1.2 wire ID also selects the signature family. TLS 1.3 separates the two.
const SUITES: &[(u16, TlsCipherSuite, Authentication)] = &[
    (TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256, TlsCipherSuite::Aes128GcmSha256, Authentication::Ecdsa),
    (0xc02c, TlsCipherSuite::Aes256GcmSha384, Authentication::Ecdsa),
    (0xc02f, TlsCipherSuite::Aes128GcmSha256, Authentication::Rsa),
    (0xc030, TlsCipherSuite::Aes256GcmSha384, Authentication::Rsa),
    (0xcca9, TlsCipherSuite::ChaCha20Poly1305Sha256, Authentication::Ecdsa),
    (0xcca8, TlsCipherSuite::ChaCha20Poly1305Sha256, Authentication::Rsa),
];

#[derive(Default)]
pub(super) struct ClientHandshake {
    auth: Authentication,
    pub(super) status: bool,
    ticket: bool,
    renegotiation: bool,
    share: Vec<u8>,
}

pub(super) fn check_downgrade(random: &[u8; 32]) -> Result<(), TlsError> {
    if random[24..] == DOWNGRADE_TLS12 || random[24..] == DOWNGRADE_TLS11 {
        return Err(TlsError::IllegalParameter);
    }
    Ok(())
}

/// P_hash from RFC 5246 §5. The seed includes the label in every HMAC.
fn p_hash<const N: usize>(
    hmac: fn(&[u8], &[&[u8]]) -> [u8; N], secret: &[u8], label: &[u8], seed: &[u8], out: &mut [u8],
) {
    let mut a = hmac(secret, &[label, seed]);
    for (i, chunk) in out.chunks_mut(N).enumerate() {
        if i != 0 { a = hmac(secret, &[&a]); }
        let block = hmac(secret, &[&a, label, seed]);
        chunk.copy_from_slice(&block[..chunk.len()]);
    }
}

pub(super) fn prf12(secret: &[u8], label: &[u8], seed: &[u8], out: &mut [u8]) {
    p_hash(crypto::hmac_sha256, secret, label, seed, out);
}

fn prf12_sha384(secret: &[u8], label: &[u8], seed: &[u8], out: &mut [u8]) {
    p_hash(crate::hash_ext::hmac_sha384, secret, label, seed, out);
}

impl TlsConn {
    /// The negotiated wire cipher suite ID for either protocol, after peer authentication.
    pub fn cipher_suite_id(&self) -> Option<u16> {
        match self.version()? {
            NegotiatedVersion::Tls13 => Some(self.suite as u16),
            NegotiatedVersion::Tls12Compat if !self.is_client => Some(TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256),
            NegotiatedVersion::Tls12Compat => SUITES.iter().find_map(|&(id, cipher, auth)| {
                (cipher == self.suite && auth == self.client12.auth).then_some(id)
            }),
        }
    }

    pub(super) fn client12_on_server_hello(
        &mut self, msg: &[u8], random: [u8; 32], suite: u16, extensions: &[u8],
    ) -> Result<(), TlsError> {
        let &(_, cipher, auth) = SUITES.iter().find(|&&(id, _, _)| id == suite).ok_or(TlsError::IllegalParameter)?;
        self.suite = cipher;
        self.client12.auth = auth;
        let mut exts = Reader(extensions);
        let mut seen = Vec::new();
        while !exts.done() {
            let kind = exts.u16()?;
            let mut data = Reader(exts.vec16()?);
            if seen.contains(&kind) { return Err(TlsError::IllegalParameter); }
            seen.push(kind);
            match kind {
                EXT_SUPPORTED_VERSIONS => continue, // Checked by the common ServerHello parser.
                EXT_SERVER_NAME if self.client_cfg.sni().is_some() => {}
                EXT_EXTENDED_MASTER_SECRET => self.ems12 = true,
                EXT_RENEGOTIATION_INFO => {
                    if !data.vec8()?.is_empty() { return Err(TlsError::IllegalParameter); }
                    self.client12.renegotiation = true;
                }
                EXT_EC_POINT_FORMATS => {
                    if !data.vec8()?.contains(&0) { return Err(TlsError::IllegalParameter); }
                }
                EXT_ALPN => {
                    self.client_read_alpn(data)?;
                    continue;
                }
                EXT_SESSION_TICKET => self.client12.ticket = true,
                EXT_STATUS_REQUEST => self.client12.status = true,
                EXT_SIGNED_CERTIFICATE_TIMESTAMP => {
                    let mut list = Reader(data.vec16()?);
                    if list.done() { return Err(TlsError::DecodeError); }
                    while !list.done() {
                        if list.vec16()?.is_empty() { return Err(TlsError::DecodeError); }
                    }
                }
                _ => return Err(TlsError::IllegalParameter),
            }
            data.end()?;
        }
        self.hybrid = None;
        self.client_cfg.resumption_ticket = None;
        self.peer_random = random;
        self.version = Some(NegotiatedVersion::Tls12Compat);
        self.transcript.select_suite(self.suite);
        self.transcript.update(msg);
        self.state = State::Client12WaitCertificate;
        Ok(())
    }

    pub(super) fn client12_on_status(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        let mut r = Reader(&msg[4..]);
        if r.u8()? != 1 || r.vec24()?.is_empty() { return Err(TlsError::DecodeError); }
        r.end()?;
        self.transcript.update(msg);
        self.state = State::Client12WaitServerKeyExchange;
        Ok(())
    }

    pub(super) fn client12_on_server_key_exchange(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        let body = &msg[4..];
        let mut r = Reader(body);
        if r.u8()? != 3 { return Err(TlsError::IllegalParameter); }
        let group = r.u16()?;
        if !matches!(group, GROUP_X25519 | GROUP_P256 | GROUP_P384) {
            return Err(TlsError::IllegalParameter);
        }
        let share = r.vec8()?;
        let params = &body[..body.len() - r.0.len()];
        let scheme = r.u16()?;
        let sig = r.vec16()?;
        r.end()?;
        if !tls13_verify::offered_sig_schemes(self.client_cfg.hello_profile).contains(&scheme) {
            return Err(TlsError::IllegalParameter);
        }
        let der = self.peer_cert_der().ok_or(TlsError::BadCertificate)?;
        let leaf = x509::parse_cert(der).map_err(|_| TlsError::BadCertificate)?;
        match (&self.client12.auth, &leaf.pub_key) {
            (Authentication::Ecdsa, x509::SubjectPublicKey::P256(_) | x509::SubjectPublicKey::P384(_))
            | (Authentication::Rsa, x509::SubjectPublicKey::Rsa { .. }) => {}
            _ => return Err(TlsError::IllegalParameter),
        }
        let signed = [&self.random[..], &self.peer_random[..], params].concat();
        tls13_verify::verify_signature(&leaf.pub_key, scheme, &signed, sig, NegotiatedVersion::Tls12Compat)?;
        self.group = group;
        self.client12.share = share.to_vec();
        self.transcript.update(msg);
        self.state = State::Client12WaitServerHelloDone;
        Ok(())
    }

    pub(super) fn client12_on_server_hello_done(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        if msg.len() != 4 { return Err(TlsError::DecodeError); }
        self.key_change_aligned()?;
        let share = std::mem::take(&mut self.client12.share);
        let pms = self.key_exchange(self.group, &share)?;
        let public = self.public_share(self.group);
        let cke = handshake(HS_CLIENT_KEY_EXCHANGE, |m| prefixed(m, 1, |m| m.extend_from_slice(&public)));
        self.transcript.update(msg);
        self.transcript.update(&cke);
        self.send_handshake(&cke)?;
        self.derive_keys12(pms);
        self.send_finished12()?;
        self.state = if self.client12.ticket { State::Client12WaitNewSessionTicket } else { State::Client12WaitChangeCipherSpec };
        Ok(())
    }

    pub(super) fn client12_on_ticket(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        // RFC 5077: authenticate the ticket in Finished, without caching a TLS 1.2 session.
        let mut r = Reader(&msg[4..]);
        r.take(4)?;
        r.vec16()?;
        r.end()?;
        self.transcript.update(msg);
        self.state = State::Client12WaitChangeCipherSpec;
        Ok(())
    }

    pub(super) fn server12_on_client_hello(&mut self, msg: &[u8], hello: ClientHello) -> Result<(), TlsError> {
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
        self.transcript.select_suite(self.suite);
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
        let cert = self.server_certificate(false)?;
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

    pub(super) fn server12_on_client_key_exchange(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        let mut r = Reader(&msg[4..]);
        let share = r.vec8()?;
        r.end()?;
        let pms = self.key_exchange(self.group, share)?;
        self.transcript.update(msg);
        self.derive_keys12(pms);
        self.state = State::Server12WaitChangeCipherSpec;
        Ok(())
    }

    fn suite_prf12(&self) -> fn(&[u8], &[u8], &[u8], &mut [u8]) {
        match self.suite {
            TlsCipherSuite::Aes256GcmSha384 => prf12_sha384,
            _ => prf12,
        }
    }

    /// The EMS session hash includes ClientKeyExchange. The expansion seed reverses the randoms.
    fn derive_keys12(&mut self, mut pms: Vec<u8>) {
        self.clear_ephemeral_keys();
        let prf = self.suite_prf12();
        let (cr, sr) = if self.is_client { (&self.random[..], &self.peer_random[..]) } else { (&self.peer_random[..], &self.random[..]) };
        if self.ems12 {
            prf(&pms, b"extended master secret", self.transcript_hash().as_slice(), &mut self.master12);
        } else {
            prf(&pms, b"master secret", &[cr, sr].concat(), &mut self.master12);
        }
        pms.fill(0);
        let key = self.suite.key_len();
        let iv = if self.suite == TlsCipherSuite::ChaCha20Poly1305Sha256 { 12 } else { 4 };
        let mut block = [0u8; 2 * (32 + 12)];
        prf(&self.master12, b"key expansion", &[sr, cr].concat(), &mut block[..2 * (key + iv)]);
        let client = Protect::tls12(self.suite, &block[..key], &block[2 * key..2 * key + iv]).with_backends(&self.client_cfg);
        let server = Protect::tls12(self.suite, &block[key..2 * key], &block[2 * key + iv..2 * (key + iv)]).with_backends(&self.client_cfg);
        block.fill(0);
        let (read, write) = if self.is_client { (server, client) } else { (client, server) };
        self.pending_read12 = Some(read);
        self.pending_write12 = Some(write);
    }

    fn verify_data12(&self, client: bool) -> [u8; 12] {
        let mut verify = [0u8; 12];
        let label = if client { b"client finished" } else { b"server finished" };
        let prf = self.suite_prf12();
        prf(&self.master12, label, self.transcript_hash().as_slice(), &mut verify);
        verify
    }

    fn send_finished12(&mut self) -> Result<(), TlsError> {
        let verify = self.verify_data12(self.is_client);
        let write = self.pending_write12.take().ok_or(TlsError::InternalError)?;
        plain_record(&mut self.tx, CT_CHANGE_CIPHER_SPEC, 0x0303, &[1]);
        self.write = Some(write);
        let fin = handshake(HS_FINISHED, |m| m.extend_from_slice(&verify));
        self.transcript.update(&fin);
        self.send_handshake(&fin)
    }

    pub(super) fn on_finished12(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        self.key_change_aligned()?;
        if !crypto::constant_time_eq(&msg[4..], &self.verify_data12(!self.is_client)) {
            return Err(TlsError::DecryptError);
        }
        self.transcript.update(msg);
        if !self.is_client { self.send_finished12()?; }
        self.master12.fill(0);
        self.state = State::Connected;
        Ok(())
    }
}
