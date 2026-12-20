//! DTLS 1.2 for a fingerprint-pinned WebRTC data channel. Input and output
//! are UDP payloads, and timer deadlines are in the caller's milliseconds.

pub mod auth;
#[cfg(target_os = "linux")]
pub mod camera;
mod flight;
mod handshake;
mod record;

pub use self::auth::{format_sdp_fingerprint, parse_sdp_fingerprint, Fingerprints};

use self::{
    flight::{Flight, Message},
    handshake as hs,
};
use crate::{srtp::SrtpKeys, wipe, Secret};
use makepad_network::{
    digest::sha256_hash,
    p2p::seal::hmac_sha256_parts,
    tls::{self, X963_KEY_LEN},
};
use std::{collections::VecDeque, io};

pub const MTU: usize = 1200;
pub const MAX_RECORD: usize = MTU - record::HEADER - record::OVERHEAD;

fn prf(secret: &[u8], label: &[u8], seed: &[u8], output: &mut [u8]) {
    let mut a = Secret(hmac_sha256_parts(secret, &[label, seed]));
    for chunk in output.chunks_mut(32) {
        let block = Secret(hmac_sha256_parts(secret, &[&a.0, label, seed]));
        chunk.copy_from_slice(&block.0[..chunk.len()]);
        a = Secret(hmac_sha256_parts(secret, &[&a.0]));
    }
}

fn master_secret(pms: &Secret<32>, client: &[u8; 32], server: &[u8; 32], transcript: &[u8], ems: bool) -> Secret<48> {
    let mut master = Secret([0; 48]);
    if ems {
        prf(&pms.0, b"extended master secret", &sha256_hash(transcript), &mut master.0);
    } else {
        prf(&pms.0, b"master secret", &[&client[..], server].concat(), &mut master.0);
    }
    master
}

fn key_block(master: &Secret<48>, client: &[u8; 32], server: &[u8; 32]) -> Secret<40> {
    let mut keys = Secret([0; 40]);
    prf(&master.0, b"key expansion", &[&server[..], client].concat(), &mut keys.0);
    keys
}

fn finished(master: &Secret<48>, from_server: bool, transcript: &[u8]) -> [u8; 12] {
    let mut verify = [0; 12];
    let label = if from_server { b"server finished" } else { b"client finished" };
    prf(&master.0, label, &sha256_hash(transcript), &mut verify);
    verify
}

pub struct ServerIdentity {
    pub key: [u8; X963_KEY_LEN],
    pub cert_der: Vec<u8>,
}

impl ServerIdentity {
    pub fn generate() -> io::Result<Self> {
        let key = Secret(tls::generate_p256()?);
        let mut identity = tls::TlsIdentity::in_memory(key.0, "WebRTC", None)?;
        let result = Self { key: identity.key, cert_der: identity.cert_der };
        wipe(&mut identity.key);
        Ok(result)
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        tls::fingerprint(&self.cert_der)
    }
}

impl Drop for ServerIdentity {
    fn drop(&mut self) {
        wipe(&mut self.key);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DtlsClose {
    PeerClosed,
    PeerAlert(u8),
    Refused(&'static str),
    BadPin,
    Local,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DtlsEvent {
    Handshaking,
    Open,
    Closed(DtlsClose),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteError {
    NotOpen,
    TooLong,
    Closed(DtlsClose),
}

pub struct DtlsServer(Session);
pub struct Client(Session);

// Both roles have the same datagram and timer interface. Role-specific
// construction is the only way to enter the handshake.
macro_rules! endpoint {
    ($name:ident) => {
        impl $name {
            pub fn state(&self) -> DtlsEvent {
                self.0.state
            }
            /// Returns directional SRTP keys once the negotiated handshake is open.
            pub fn srtp_keys(&self) -> Option<SrtpKeys> {
                self.0.srtp_keys.clone()
            }
            /// The peer's certificate (DER), once it matched the fingerprint.
            pub fn peer_certificate(&self) -> Option<&[u8]> {
                self.0.peer_certificate.as_deref()
            }
            pub fn dropped(&self) -> u64 {
                self.0.dropped
            }
            pub fn transmit(&mut self) -> Option<Vec<u8>> {
                self.0.output.pop_front()
            }
            pub fn read(&mut self) -> Option<Vec<u8>> {
                self.0.input.pop_front()
            }
            pub fn next_timeout(&self) -> Option<u64> {
                self.0.flight.next_timeout()
            }
            pub fn timeout(&mut self, now_ms: u64) -> Result<(), DtlsClose> {
                self.0.timeout(now_ms)
            }
            pub fn receive(&mut self, datagram: &[u8], now_ms: u64) -> Result<(), DtlsClose> {
                self.0.receive(datagram, now_ms)
            }
            pub fn write(&mut self, record: &[u8]) -> Result<(), WriteError> {
                self.0.write(record)
            }
            pub fn close(&mut self) {
                self.0.close();
            }
        }
    };
}
endpoint!(DtlsServer);
endpoint!(Client);

impl DtlsServer {
    pub fn new(identity: &ServerIdentity, _now_ms: u64) -> io::Result<Self> {
        Self::with_mutual_auth_and_cookie(identity, None, None, _now_ms)
    }

    /// Starts a DTLS 1.2 server requiring mutual client certificate authentication pinned to
    /// `remote` (SHA-256 of the DER leaf certificates the peer may show, from SDP `a=fingerprint`).
    pub fn with_remote_fingerprint(
        identity: &ServerIdentity,
        remote: impl Into<Fingerprints>,
        _now_ms: u64,
    ) -> io::Result<Self> {
        Self::start(identity, Some(remote.into()), None)
    }

    /// Starts a DTLS 1.2 server with optional mutual client fingerprint pinning and optional
    /// stateless `HelloVerifyRequest` cookie challenge (RFC 6347 §4.2.1).
    pub fn with_mutual_auth_and_cookie(
        identity: &ServerIdentity,
        remote_fingerprint: Option<[u8; 32]>,
        cookie: Option<Vec<u8>>,
        _now_ms: u64,
    ) -> io::Result<Self> {
        Self::start(identity, remote_fingerprint.map(Into::into), cookie)
    }

    fn start(identity: &ServerIdentity, remote_pin: Option<Fingerprints>, cookie: Option<Vec<u8>>) -> io::Result<Self> {
        if identity.cert_der.is_empty() || identity.cert_der.len() > hs::MAX_MESSAGE - 6 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "DTLS certificate length"));
        }
        if let Some(c) = &cookie {
            if c.is_empty() || c.len() > 255 {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "DTLS cookie length"));
            }
        }
        let identity = ServerIdentity { key: identity.key, cert_der: identity.cert_der.clone() };
        Ok(Self(Session::new(Role::Server {
            identity: Some(identity),
            remote_pin,
            cookie,
            hvr_sent: false,
            client_signer: None,
            client_cert_verified: false,
        })))
    }

    /// Pins the expected remote client SHA-256 certificate fingerprint before the handshake starts.
    pub fn pin_remote_fingerprint(&mut self, fingerprint: [u8; 32]) {
        if let Role::Server { remote_pin, .. } = &mut self.0.role {
            *remote_pin = Some(fingerprint.into());
        }
    }
}

impl Client {
    /// Starts a handshake with the SHA-256 fingerprint supplied by the invite.
    pub fn new(fingerprint: [u8; 32], now_ms: u64) -> io::Result<Self> {
        Self::start(fingerprint.into(), None, now_ms, |_| {})
    }

    /// Starts a handshake offering SRTP_AES128_CM_HMAC_SHA1_80 with an empty MKI.
    pub fn with_srtp(fingerprint: [u8; 32], now_ms: u64) -> io::Result<Self> {
        Self::offer_srtp(fingerprint, now_ms, hs::SRTP_SELECTION)
    }

    /// Starts a handshake with a client certificate identity for mutual DTLS authentication
    /// (answering server `CertificateRequest` with `Certificate` + `CertificateVerify`),
    /// optionally negotiating DTLS-SRTP (`use_srtp`).
    pub fn with_identity(
        remote: impl Into<Fingerprints>,
        identity: &ServerIdentity,
        srtp: bool,
        now_ms: u64,
    ) -> io::Result<Self> {
        if identity.cert_der.is_empty() || identity.cert_der.len() > hs::MAX_MESSAGE - 6 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "DTLS certificate length"));
        }
        let cloned = ServerIdentity { key: identity.key, cert_der: identity.cert_der.clone() };
        let mut client = Self::start(remote.into(), Some(cloned), now_ms, |hello| {
            if srtp {
                hs::offer_srtp(hello, hs::SRTP_SELECTION);
            }
        })?;
        client.0.srtp = srtp;
        Ok(client)
    }

    fn offer_srtp(pin: [u8; 32], now: u64, profiles_and_mki: &[u8]) -> io::Result<Self> {
        let mut client = Self::start(pin.into(), None, now, |hello| hs::offer_srtp(hello, profiles_and_mki))?;
        client.0.srtp = true;
        Ok(client)
    }

    fn start(
        pin: Fingerprints,
        identity: Option<ServerIdentity>,
        now: u64,
        prepare: impl FnOnce(&mut Vec<u8>),
    ) -> io::Result<Self> {
        let mut random = [0; 32];
        tls::os_random(&mut random)?;
        Self::with_random_identity(pin, identity, now, random, prepare)
    }

    #[cfg(test)]
    fn with_random(pin: [u8; 32], now: u64, random: [u8; 32], prepare: impl FnOnce(&mut Vec<u8>)) -> io::Result<Self> {
        Self::with_random_identity(pin.into(), None, now, random, prepare)
    }

    fn with_random_identity(
        pin: Fingerprints,
        identity: Option<ServerIdentity>,
        now: u64,
        random: [u8; 32],
        prepare: impl FnOnce(&mut Vec<u8>),
    ) -> io::Result<Self> {
        let mut s = Session::new(Role::Client {
            pin,
            identity,
            signer: None,
            peer_key: None,
            cert_requested: false,
            shd_seen: false,
            hvr_seen: false,
        });
        s.client_random = random;
        let mut body = hs::client_hello(&random);
        prepare(&mut body);
        let hello = s.outgoing(hs::CLIENT_HELLO, body);
        s.flight = Flight::new(vec![hello], now, true);
        s.flight.send(&mut s.records, &mut s.output)?;
        Ok(Self(s))
    }

    #[cfg(test)]
    fn padded(pin: [u8; 32], now: u64) -> io::Result<Self> {
        Self::start(pin.into(), None, now, |body| hs::pad_client_hello(body, 1413))
    }
}

enum Role {
    Server {
        identity: Option<ServerIdentity>,
        remote_pin: Option<Fingerprints>,
        cookie: Option<Vec<u8>>,
        hvr_sent: bool,
        client_signer: Option<[u8; 65]>,
        client_cert_verified: bool,
    },
    Client {
        pin: Fingerprints,
        identity: Option<ServerIdentity>,
        signer: Option<[u8; 65]>,
        peer_key: Option<[u8; 65]>,
        cert_requested: bool,
        shd_seen: bool,
        hvr_seen: bool,
    },
}

struct Session {
    role: Role,
    state: DtlsEvent,
    client_random: [u8; 32],
    server_random: [u8; 32],
    ems: bool,
    // On the client this starts as the offer and becomes the negotiated result at ServerHello.
    srtp: bool,
    srtp_keys: Option<SrtpKeys>,
    peer_certificate: Option<Vec<u8>>,
    ephemeral: Option<Secret<X963_KEY_LEN>>,
    master: Option<Secret<48>>,
    transcript: Vec<u8>,
    expected: u16,
    base_peer_seq: u16,
    write_seq: u16,
    partial: hs::Reassembly,
    write_epoch: u16,
    records: record::Records,
    flight: Flight,
    peer_finished: Option<[u8; 12]>,
    input: VecDeque<Vec<u8>>,
    output: VecDeque<Vec<u8>>,
    dropped: u64,
}

const INTERNAL: hs::Failure = hs::Failure(80, "DTLS cryptographic operation failed");
const UNEXPECTED: hs::Failure = hs::Failure(10, "unexpected handshake message");
const BAD_SIGNATURE: hs::Failure = hs::Failure(51, "invalid key exchange signature");
const BAD_FINISHED: hs::Failure = hs::Failure(51, "invalid Finished");

impl Session {
    fn new(role: Role) -> Self {
        Self {
            role,
            state: DtlsEvent::Handshaking,
            client_random: [0; 32],
            server_random: [0; 32],
            ems: true,
            srtp: false,
            srtp_keys: None,
            peer_certificate: None,
            ephemeral: None,
            master: None,
            transcript: Vec::new(),
            expected: 0,
            base_peer_seq: 0,
            write_seq: 0,
            partial: Default::default(),
            write_epoch: 0,
            records: record::Records::new(),
            flight: Flight::default(),
            peer_finished: None,
            input: VecDeque::new(),
            output: VecDeque::new(),
            dropped: 0,
        }
    }

    fn server(&self) -> bool {
        matches!(self.role, Role::Server { .. })
    }
    fn peer_finished_seq(&self) -> u16 {
        match &self.role {
            Role::Server { remote_pin, .. } => {
                self.base_peer_seq + if remote_pin.is_some() { 4 } else { 2 }
            }
            Role::Client { cert_requested, .. } => {
                self.base_peer_seq + if *cert_requested { 5 } else { 4 }
            }
        }
    }
    fn max_admitted_peer_seq(&self) -> u16 {
        match &self.role {
            Role::Server { cookie, hvr_sent, .. } => {
                if cookie.is_some() && !*hvr_sent {
                    0
                } else {
                    self.peer_finished_seq()
                }
            }
            Role::Client { shd_seen, hvr_seen, .. } => {
                if *shd_seen {
                    self.peer_finished_seq()
                } else if *hvr_seen {
                    6
                } else {
                    5
                }
            }
        }
    }
    fn discard(&mut self) {
        self.dropped = self.dropped.saturating_add(1);
    }

    fn outgoing(&mut self, kind: u8, body: Vec<u8>) -> Message {
        let seq = self.write_seq;
        self.write_seq = self.write_seq.saturating_add(1);
        hs::fragment(&mut self.transcript, kind, seq, &body, 0, body.len());
        Message::Handshake { epoch: self.write_epoch, kind, seq, body }
    }

    fn outgoing_unrecorded(&mut self, kind: u8, body: Vec<u8>) -> Message {
        let seq = self.write_seq;
        self.write_seq = self.write_seq.saturating_add(1);
        Message::Handshake { epoch: self.write_epoch, kind, seq, body }
    }

    fn start_flight(&mut self, messages: Vec<Message>, now: u64, timed: bool) -> hs::Parsed<()> {
        self.flight = Flight::new(messages, now, timed);
        self.flight.send(&mut self.records, &mut self.output).map_err(|_| INTERNAL)
    }

    fn send_server_hello(&mut self, offer: hs::Hello, now: u64) -> hs::Parsed<()> {
        if !offer.ems {
            return Err(hs::Failure(40, "extended master secret required"));
        }
        let Role::Server { identity, remote_pin, .. } = &mut self.role else {
            return Err(UNEXPECTED);
        };
        let id = identity.take().ok_or(UNEXPECTED)?;
        let mutual = remote_pin.is_some();
        self.client_random = offer.random;
        self.ems = offer.ems;
        self.srtp = offer.srtp;
        tls::os_random(&mut self.server_random).map_err(|_| INTERNAL)?;
        let key = Secret(tls::generate_p256().map_err(|_| INTERNAL)?);
        let params = hs::server_params(&key.0[..65]);
        let signed = [&self.client_random[..], &self.server_random, &params].concat();
        let sig = tls::sign_p256_sha256(&id.key, &signed).map_err(|_| INTERNAL)?;
        self.ephemeral = Some(key);
        let mut messages = vec![
            self.outgoing(hs::SERVER_HELLO, hs::server_hello(&offer, &self.server_random)),
            self.outgoing(hs::CERTIFICATE, hs::certificate(&id.cert_der)),
            self.outgoing(hs::SERVER_KEY_EXCHANGE, hs::signed_exchange(params, &sig)),
        ];
        if mutual {
            messages.push(self.outgoing(auth::CERTIFICATE_REQUEST, auth::certificate_request()));
        }
        messages.push(self.outgoing(hs::SERVER_HELLO_DONE, vec![]));
        self.start_flight(messages, now, true)
    }

    fn install_keys(&mut self, our_key: Secret<X963_KEY_LEN>, peer: &[u8; 65]) -> hs::Parsed<()> {
        let pms = Secret(tls::ecdh_p256(&our_key.0, peer).map_err(|_| hs::BAD_POINT)?);
        let master = master_secret(&pms, &self.client_random, &self.server_random, &self.transcript, self.ems);
        let keys = key_block(&master, &self.client_random, &self.server_random);
        self.records.install(&keys, self.server()).map_err(|_| INTERNAL)?;
        self.master = Some(master);
        Ok(())
    }

    fn export_srtp(&self) -> hs::Parsed<SrtpKeys> {
        let master = self.master.as_ref().ok_or(UNEXPECTED)?;
        let mut seed = [0; 64];
        seed[..32].copy_from_slice(&self.client_random);
        seed[32..].copy_from_slice(&self.server_random);
        let mut material = Secret([0; 60]);
        prf(&master.0, b"EXTRACTOR-dtls_srtp", &seed, &mut material.0);
        Ok(SrtpKeys::split(material, self.server()))
    }

    fn send_client_keys(&mut self, now: u64) -> hs::Parsed<()> {
        let Role::Client { identity, peer_key, cert_requested, .. } = &mut self.role else {
            return Err(UNEXPECTED);
        };
        let point = peer_key.take().ok_or(UNEXPECTED)?;
        let client_id = if *cert_requested {
            Some(identity.take().ok_or(hs::UNSUPPORTED)?)
        } else {
            None
        };
        let key = Secret(tls::generate_p256().map_err(|_| INTERNAL)?);
        let mut messages = Vec::with_capacity(5);
        if let Some(id) = &client_id {
            messages.push(self.outgoing(hs::CERTIFICATE, hs::certificate(&id.cert_der)));
        }
        messages.push(self.outgoing(hs::CLIENT_KEY_EXCHANGE, hs::client_key_exchange(&key.0[..65])));
        self.install_keys(key, &point)?;
        if let Some(id) = client_id {
            let sig = tls::sign_p256_sha256(&id.key, &self.transcript).map_err(|_| INTERNAL)?;
            let cv = auth::certificate_verify(&sig).ok_or(INTERNAL)?;
            messages.push(self.outgoing(auth::CERTIFICATE_VERIFY, cv));
        }
        self.send_finished(messages, now, false)
    }

    fn send_finished(&mut self, mut messages: Vec<Message>, now: u64, server: bool) -> hs::Parsed<()> {
        let verify = finished(self.master.as_ref().ok_or(UNEXPECTED)?, server, &self.transcript);
        messages.push(Message::ChangeCipherSpec);
        self.write_epoch = 1;
        messages.push(self.outgoing(hs::FINISHED, verify.to_vec()));
        self.start_flight(messages, now, !server)
    }

    fn complete(&mut self, kind: u8, body: &[u8], now: u64) -> hs::Parsed<()> {
        let seq = self.expected;
        let server = self.server();

        // Special-case messages excluded from the handshake transcript (RFC 6347 §4.2.1):
        // 1. Server receiving an initial ClientHello without the expected HVR cookie.
        if server && kind == hs::CLIENT_HELLO {
            let offer = hs::parse_client_hello(body)?;
            if let Role::Server { cookie: Some(expected_cookie), hvr_sent, .. } = &mut self.role {
                if !*hvr_sent && offer.cookie.as_slice() != expected_cookie.as_slice() {
                    if seq != 0 {
                        return Err(UNEXPECTED);
                    }
                    let hvr_body = auth::hello_verify_request(expected_cookie).ok_or(INTERNAL)?;
                    *hvr_sent = true;
                    self.expected = 1;
                    let hvr = self.outgoing_unrecorded(auth::HELLO_VERIFY_REQUEST, hvr_body);
                    return self.start_flight(vec![hvr], now, false);
                }
                if offer.cookie.as_slice() != expected_cookie.as_slice() {
                    return Err(UNEXPECTED);
                }
            } else if seq != 0 {
                return Err(UNEXPECTED);
            }
            self.base_peer_seq = seq;
            hs::fragment(&mut self.transcript, kind, seq, body, 0, body.len());
            self.expected = seq.saturating_add(1);
            return self.send_server_hello(offer, now);
        }

        // 2. Client receiving HelloVerifyRequest (seq 0, once per handshake).
        if !server && seq == 0 && kind == auth::HELLO_VERIFY_REQUEST {
            let cookie = auth::parse_hello_verify_request(body)?.to_vec();
            let Role::Client { hvr_seen, .. } = &mut self.role else {
                return Err(UNEXPECTED);
            };
            if *hvr_seen {
                return Err(UNEXPECTED);
            }
            *hvr_seen = true;
            self.transcript.clear();
            self.expected = 1;
            let hello_body = auth::client_hello_with_cookie(&self.client_random, &cookie, self.srtp)?;
            let hello = self.outgoing(hs::CLIENT_HELLO, hello_body);
            return self.start_flight(vec![hello], now, true);
        }

        // Verify CertificateVerify against transcript *before* appending it (RFC 5246 §7.4.8).
        if server && kind == auth::CERTIFICATE_VERIFY {
            let expected_seq = self.base_peer_seq.saturating_add(3);
            let Role::Server { remote_pin, client_signer, client_cert_verified, .. } = &mut self.role else {
                return Err(UNEXPECTED);
            };
            if remote_pin.is_none() || seq != expected_seq {
                return Err(UNEXPECTED);
            }
            let sig = auth::parse_certificate_verify(body)?;
            let signer = client_signer.take().ok_or(UNEXPECTED)?;
            if !tls::verify_p256_sha256(&signer, &self.transcript, sig) {
                return Err(BAD_SIGNATURE);
            }
            *client_cert_verified = true;
            hs::fragment(&mut self.transcript, kind, seq, body, 0, body.len());
            self.expected = seq.saturating_add(1);
            return Ok(());
        }

        // Verify Finished with the transcript *before* appending it.
        if kind == hs::FINISHED && seq == self.peer_finished_seq() {
            if self.records.read_epoch != 1 {
                return Err(UNEXPECTED);
            }
            if let Role::Server { remote_pin: Some(_), client_cert_verified: false, .. } = &self.role {
                return Err(UNEXPECTED);
            }
            if body.len() != 12 {
                return Err(hs::MALFORMED);
            }
            let verify = finished(self.master.as_ref().ok_or(UNEXPECTED)?, !server, &self.transcript);
            if !tls::constant_time_eq(body, &verify) {
                return Err(BAD_FINISHED);
            }
            self.peer_finished = Some(verify);
        }

        hs::fragment(&mut self.transcript, kind, seq, body, 0, body.len());
        self.expected = seq.saturating_add(1);

        if server {
            let rel = seq.checked_sub(self.base_peer_seq).ok_or(UNEXPECTED)?;
            let mutual = matches!(self.role, Role::Server { remote_pin: Some(_), .. });
            match (mutual, rel, kind) {
                (true, 1, hs::CERTIFICATE) => {
                    let der = hs::leaf(body)?;
                    let Role::Server { remote_pin, client_signer, .. } = &mut self.role else {
                        return Err(UNEXPECTED);
                    };
                    if !remote_pin.as_ref().ok_or(UNEXPECTED)?.accept(der) {
                        self.terminate(DtlsClose::BadPin, Some([2, 42]));
                        return Ok(());
                    }
                    *client_signer = Some(tls::x509::leaf_point_and_fleet_identity(der).ok_or(hs::MALFORMED)?.0);
                    self.peer_certificate = Some(der.to_vec());
                    Ok(())
                }
                (false, 1, hs::CLIENT_KEY_EXCHANGE) | (true, 2, hs::CLIENT_KEY_EXCHANGE) => {
                    let peer = hs::parse_client_key_exchange(body)?;
                    let key = self.ephemeral.take().ok_or(UNEXPECTED)?;
                    self.install_keys(key, peer)?;
                    self.flight.stop_timer();
                    Ok(())
                }
                (false, 2, hs::FINISHED) | (true, 4, hs::FINISHED) => {
                    self.send_finished(Vec::new(), now, true)?;
                    if self.srtp {
                        self.srtp_keys = Some(self.export_srtp()?);
                    }
                    self.master = None;
                    self.transcript = Vec::new();
                    self.state = DtlsEvent::Open;
                    Ok(())
                }
                _ => Err(UNEXPECTED),
            }
        } else {
            let hvr_seen = matches!(self.role, Role::Client { hvr_seen: true, .. });
            let sh_expected = if hvr_seen { 1 } else { 0 };
            if seq == sh_expected && kind == hs::SERVER_HELLO {
                self.base_peer_seq = seq;
                (self.server_random, self.srtp) = hs::negotiated_server_hello(body, self.srtp)?;
                return Ok(());
            }
            let rel = seq.checked_sub(self.base_peer_seq).ok_or(UNEXPECTED)?;
            let cert_req = matches!(self.role, Role::Client { cert_requested: true, .. });
            match (cert_req, rel, kind) {
                (_, 1, hs::CERTIFICATE) => {
                    let der = hs::leaf(body)?;
                    let Role::Client { pin, signer, identity, .. } = &mut self.role else {
                        return Err(UNEXPECTED);
                    };
                    if !pin.accept(der) {
                        // RFC 8122 section 5: a peer that knows us by signalling hears why.
                        let alert = identity.is_some().then_some([2, 42]);
                        self.terminate(DtlsClose::BadPin, alert);
                        return Ok(());
                    }
                    *signer = Some(tls::x509::leaf_point_and_fleet_identity(der).ok_or(hs::MALFORMED)?.0);
                    self.peer_certificate = Some(der.to_vec());
                    Ok(())
                }
                (_, 2, hs::SERVER_KEY_EXCHANGE) => {
                    let exchange = hs::parse_exchange(body)?;
                    let Role::Client { signer, peer_key, .. } = &mut self.role else {
                        return Err(UNEXPECTED);
                    };
                    let signed = [&self.client_random[..], &self.server_random, exchange.params].concat();
                    if !tls::verify_p256_sha256(&signer.take().ok_or(UNEXPECTED)?, &signed, exchange.signature) {
                        return Err(BAD_SIGNATURE);
                    }
                    *peer_key = Some(*exchange.point);
                    Ok(())
                }
                (false, 3, auth::CERTIFICATE_REQUEST) => {
                    auth::parse_certificate_request(body)?;
                    if let Role::Client { cert_requested, .. } = &mut self.role {
                        *cert_requested = true;
                    }
                    Ok(())
                }
                (false, 3, hs::SERVER_HELLO_DONE) | (true, 4, hs::SERVER_HELLO_DONE) => {
                    if !body.is_empty() {
                        return Err(hs::MALFORMED);
                    }
                    if let Role::Client { shd_seen, .. } = &mut self.role {
                        *shd_seen = true;
                    }
                    self.send_client_keys(now)
                }
                (false, 4, hs::FINISHED) | (true, 5, hs::FINISHED) => {
                    self.flight = Flight::default();
                    if self.srtp {
                        self.srtp_keys = Some(self.export_srtp()?);
                    }
                    self.master = None;
                    self.transcript = Vec::new();
                    self.state = DtlsEvent::Open;
                    Ok(())
                }
                _ => Err(UNEXPECTED),
            }
        }
    }

    fn terminate(&mut self, why: DtlsClose, alert: Option<[u8; 2]>) -> DtlsClose {
        self.output.clear();
        if let Some(bytes) = alert {
            if let Ok(record) = self.records.encode(self.write_epoch, record::ALERT, &bytes) {
                self.output.push_back(record);
            }
        }
        match &mut self.role {
            Role::Server { identity, .. } | Role::Client { identity, .. } => {
                *identity = None;
            }
        }
        self.ephemeral = None;
        self.master = None;
        self.srtp_keys = None;
        self.transcript = Vec::new();
        self.records = record::Records::new();
        self.partial = Default::default();
        self.flight = Flight::default();
        self.input.clear();
        self.state = DtlsEvent::Closed(why);
        why
    }

    fn refusal(&mut self, failure: hs::Failure) -> DtlsClose {
        self.terminate(DtlsClose::Refused(failure.1), Some([2, failure.0]))
    }

    fn close(&mut self) {
        if matches!(self.state, DtlsEvent::Closed(_)) {
            return;
        }
        let notify = (self.state == DtlsEvent::Open).then_some([1, 0]);
        self.terminate(DtlsClose::Local, notify);
    }

    fn timeout(&mut self, now: u64) -> Result<(), DtlsClose> {
        if let DtlsEvent::Closed(why) = self.state {
            return Err(why);
        }
        if self.flight.expired(now) {
            self.resend()?;
        }
        Ok(())
    }
    fn resend(&mut self) -> Result<(), DtlsClose> {
        self.flight.send(&mut self.records, &mut self.output).map_err(|_| self.refusal(INTERNAL))
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), WriteError> {
        match self.state {
            DtlsEvent::Closed(why) => return Err(WriteError::Closed(why)),
            DtlsEvent::Handshaking => return Err(WriteError::NotOpen),
            DtlsEvent::Open => {}
        }
        if bytes.len() > MAX_RECORD {
            return Err(WriteError::TooLong);
        }
        let record = self
            .records
            .encode(1, record::APPLICATION, bytes)
            .map_err(|_| WriteError::Closed(self.refusal(INTERNAL)))?;
        if let Some(d) = self.output.back_mut().filter(|d| d.len() + record.len() <= MTU) {
            d.extend(record);
        } else {
            self.output.push_back(record);
        }
        Ok(())
    }

    fn receive(&mut self, mut datagram: &[u8], now: u64) -> Result<(), DtlsClose> {
        if let DtlsEvent::Closed(why) = self.state {
            return Err(why);
        }
        if datagram.is_empty() {
            self.discard();
        }
        let expected = self.expected;
        let mut resend = false;
        while !datagram.is_empty() {
            let Some(wire) = record::Wire::take(&mut datagram) else {
                self.discard();
                break;
            };
            let Some(plain) = self.records.open(&wire) else {
                self.discard();
                continue;
            };
            match wire.kind {
                record::CCS if wire.epoch == 0 && self.master.is_some() && plain.as_ref() == [1] => {
                    self.records.read_epoch = 1;
                    // No plaintext fragment can contribute to an authenticated Finished.
                    self.partial = Default::default();
                    // The client's keys answer our whole first flight: a late plaintext
                    // retransmission must not send ServerHello and the certificate again.
                    // The client keeps its own flight until our Finished arrives.
                    if self.server() {
                        self.flight.messages.clear();
                    }
                }
                record::ALERT if plain.len() == 2 && matches!(plain[0], 1 | 2) => {
                    let why = if plain[1] == 0 {
                        DtlsClose::PeerClosed
                    } else if plain[0] == 2 {
                        DtlsClose::PeerAlert(plain[1])
                    } else {
                        continue;
                    };
                    return Err(self.terminate(why, None));
                }
                record::HANDSHAKE => resend |= self.receive_handshake(wire.epoch, &plain, now)?,
                record::APPLICATION if self.state == DtlsEvent::Open => {
                    if !plain.is_empty() {
                        self.input.push_back(plain.into_owned());
                    }
                }
                _ => self.discard(),
            }
        }
        if resend && expected == self.expected {
            self.resend()?;
        }
        Ok(())
    }

    fn receive_handshake(&mut self, epoch: u16, mut input: &[u8], now: u64) -> Result<bool, DtlsClose> {
        let mut resend = false;
        if input.is_empty() {
            self.discard();
        }
        while !input.is_empty() {
            let Some(f) = hs::Fragment::take(&mut input) else {
                self.discard();
                break;
            };
            if !f.valid() {
                self.discard();
                continue;
            }
            if self.state == DtlsEvent::Open {
                let end = f.offset + f.data.len();
                if self.server()
                    && epoch == 1
                    && f.kind == hs::FINISHED
                    && f.seq == self.peer_finished_seq()
                    && f.total == 12
                    && end == f.total
                    && self.peer_finished.as_ref().is_some_and(|v| v[f.offset..end] == *f.data)
                {
                    resend = true;
                } else {
                    self.discard();
                }
                continue;
            }
            if f.seq < self.expected {
                if epoch == 0 && f.kind != hs::FINISHED && f.offset + f.data.len() == f.total {
                    resend = true;
                }
                continue;
            }
            if f.seq > self.max_admitted_peer_seq()
                || epoch != self.records.read_epoch
                || (f.kind == hs::FINISHED && epoch != 1)
                || !self.partial.insert(&f)
            {
                self.discard();
                continue;
            }
            while let Some((kind, body)) = self.partial.take(self.expected) {
                self.complete(kind, &body, now).map_err(|e| self.refusal(e))?;
                if let DtlsEvent::Closed(why) = self.state {
                    return Err(why);
                }
            }
        }
        Ok(resend)
    }
}

#[cfg(all(
    test,
    any(target_os = "macos", target_os = "ios", target_os = "tvos", target_os = "windows", target_os = "linux")
))]
mod tests;
