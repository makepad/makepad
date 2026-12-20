//! The two ways a device admits a client, and the clients it has admitted.
//!
//! **Code comparison** (nothing typed, no certificate known beforehand):
//!
//! 1. The client connects over TLS, notes the certificate it sees, makes a
//!    [`SasSession`] and sends `{ label, commitment }`.
//! 2. The device answers [`SasPending::start`]'s `{ request_id, server_nonce }`.
//! 3. The client calls [`SasSession::reveal`], shows the code and polls with
//!    `{ request_id, client_nonce }`.
//! 4. The first poll ([`SasPending::poll`]) lets the device work out the same code and
//!    show it ([`SasPending::prompts`]). The person compares the two and taps Allow
//!    ([`SasPending::approve`]) or Deny ([`SasPending::deny`]).
//! 5. The next poll returns the bearer token, once.
//!
//! The commitment is what makes six digits enough: each side's nonce is fixed before it
//! learns the other's, so an attacker between the two, with its own certificate, cannot
//! search for nonces that make the codes agree. It has one chance in a million per
//! request. That holds only if the person really compares the codes.
//!
//! **QR code:** see [`PinSession`].

use crate::{lower_hex, PairError};
use makepad_network::digest::{hmac_sha256, sha256_hash};
use makepad_network::tls::{constant_time_eq, os_random, to_hex, write_private};
use makepad_strict_json::{obj, parse, s, Value};
use std::path::Path;

pub const PIN_TTL_SECS: u64 = 300;
pub const MAX_PIN_ATTEMPTS: u8 = 3;
pub const SAS_TTL_SECS: u64 = 120;
/// Requests waiting at once, so a flood cannot fill the device's screen.
pub const MAX_PENDING_SAS: usize = 4;
pub const PROTOCOL_VERSION: u8 = 2;
/// The layout of the registry file, which changes apart from the wire protocol.
const REGISTRY_VERSION: u8 = 1;

const PROOF_CONTEXT: &[u8] = b"makepad-device-pair-v1\0";
const SAS_CONTEXT: &[u8] = b"makepad-device-pair-sas-v2\0";
const COMMIT_CONTEXT: &[u8] = b"makepad-device-pair-sas-commit-v2\0";
const MAX_LABEL_CHARS: usize = 64;

/// The six digits of a typed PIN; spaces and dashes are ignored.
pub fn normalize_pin(input: &str) -> Option<[u8; 6]> {
    let digits: Vec<u8> = input.bytes().filter(|b| !matches!(b, b' ' | b'-')).collect();
    let pin: [u8; 6] = digits.try_into().ok()?;
    pin.iter().all(u8::is_ascii_digit).then_some(pin)
}

/// `n` modulo a million, as six digits.
fn six_digits(n: u64) -> [u8; 6] {
    let mut n = n % 1_000_000;
    let mut digits = [b'0'; 6];
    for digit in digits.iter_mut().rev() {
        *digit += (n % 10) as u8;
        n /= 10;
    }
    digits
}

/// A label from the network, made fit to show: no control or text-direction characters,
/// at most [`MAX_LABEL_CHARS`].
fn clean_label(label: &str) -> String {
    let direction = |c| matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let label: String = label.chars().filter(|&c| !c.is_control() && !direction(c)).take(MAX_LABEL_CHARS).collect();
    match label.trim() {
        "" => "client".to_string(),
        label => label.to_string(),
    }
}

/// `"482 917"`, for display.
pub fn format_pin(pin: &[u8; 6]) -> String {
    let text = String::from_utf8_lossy(pin);
    format!("{} {}", &text[..3], &text[3..])
}

fn random<const N: usize>() -> Result<[u8; N], PairError> {
    let mut bytes = [0; N];
    os_random(&mut bytes).map_err(|_| PairError::Random)?;
    Ok(bytes)
}

/// A fresh nonce for one pairing attempt, as 32 hex digits.
pub fn new_client_nonce() -> Result<String, PairError> {
    Ok(to_hex(&random::<16>()?))
}

/// The client's proof that it knows `pin`, bound to the server certificate it sees:
/// `HMAC-SHA256(pin, "makepad-device-pair-v1\0" nonce "\0" cert_sha256)` in hex,
/// with both inputs in lowercase.
pub fn compute_pair_proof(pin: &[u8; 6], client_nonce_hex: &str, cert_sha256_hex: &str) -> Result<String, PairError> {
    let nonce = lower_hex(client_nonce_hex, 32..=64).ok_or(PairError::BadNonce)?;
    let cert = lower_hex(cert_sha256_hex, 64..=64).ok_or(PairError::BadFingerprint)?;
    let message = [PROOF_CONTEXT, nonce.as_bytes(), b"\0", cert.as_bytes()].concat();
    Ok(to_hex(&hmac_sha256(pin, &message)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairReject {
    /// The PIN was used, or the session ended.
    Inactive,
    Expired,
    /// The nonce or fingerprint is malformed; not counted as an attempt.
    BadRequest,
    BadProof,
    /// This was the last attempt: the PIN is dead and the device needs a new session.
    LockedOutRotated,
    LockedOut,
}

/// What the client sends first: `SHA-256("makepad-device-pair-sas-commit-v2\0" nonce)`
/// in hex, with the nonce in lowercase. It fixes the nonce without showing it.
pub fn compute_client_commitment(client_nonce_hex: &str) -> Result<String, PairError> {
    let nonce = lower_hex(client_nonce_hex, 32..=64).ok_or(PairError::BadNonce)?;
    Ok(to_hex(&sha256_hash(&[COMMIT_CONTEXT, nonce.as_bytes()].concat())))
}

/// The code both screens show: the first eight bytes, big-endian, of
/// `SHA-256("makepad-device-pair-sas-v2\0" client_nonce "\0" server_nonce "\0" cert_sha256)`
/// modulo a million, with all inputs in lowercase. It is only worth comparing when the
/// client nonce was committed to first ([`compute_client_commitment`]).
pub fn compute_sas_code(client_nonce_hex: &str, server_nonce_hex: &str, cert_sha256_hex: &str) -> Result<[u8; 6], PairError> {
    let client = lower_hex(client_nonce_hex, 32..=64).ok_or(PairError::BadNonce)?;
    let server = lower_hex(server_nonce_hex, 32..=64).ok_or(PairError::BadNonce)?;
    let cert = lower_hex(cert_sha256_hex, 64..=64).ok_or(PairError::BadFingerprint)?;
    let message = [SAS_CONTEXT, client.as_bytes(), b"\0", server.as_bytes(), b"\0", cert.as_bytes()].concat();
    let mut first = [0; 8];
    first.copy_from_slice(&sha256_hash(&message)[..8]);
    Ok(six_digits(u64::from_be_bytes(first)))
}

/// The client's side of one code comparison. Use a new one for every request.
pub struct SasSession {
    client_nonce: String,
}

impl SasSession {
    pub fn start() -> Result<Self, PairError> {
        Ok(Self { client_nonce: new_client_nonce()? })
    }

    /// Sent with the label to start a request.
    pub fn commitment(&self) -> Result<String, PairError> {
        compute_client_commitment(&self.client_nonce)
    }

    /// Takes the device's answer and the certificate of the connection it came over,
    /// and returns the nonce to poll with and the code to show.
    ///
    /// Send the nonce only over connections presenting that same certificate: whoever
    /// gets it together with the request id can collect the token. Keep requiring the
    /// certificate after pairing.
    pub fn reveal(self, server_nonce_hex: &str, cert_sha256_hex: &str) -> Result<(String, [u8; 6]), PairError> {
        let code = compute_sas_code(&self.client_nonce, server_nonce_hex, cert_sha256_hex)?;
        Ok((self.client_nonce, code))
    }
}

/// The device's answer to a new request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SasChallenge {
    pub request_id: String,
    pub server_nonce: String,
}

#[derive(Clone, Debug)]
pub struct PendingSasRequest {
    request_id: String,
    label: String,
    commitment: String,
    server_nonce: String,
    created_unix: u64,
    /// Known once the client has revealed its nonce.
    code: Option<[u8; 6]>,
    approved: bool,
}

impl PendingSasRequest {
    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    /// Chosen by whoever sent the request, and may imitate other text of the card,
    /// a code included. Show it apart from the code and as a name only.
    pub fn label(&self) -> &str {
        &self.label
    }

    fn expired(&self, now_unix: u64) -> bool {
        now_unix < self.created_unix || now_unix - self.created_unix >= SAS_TTL_SECS
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SasPoll {
    /// The person has not answered yet.
    Waiting,
    /// Allowed: the new client and its bearer token, which is returned this once.
    Paired(PairedClient, String),
    /// Denied, expired, already collected or never made.
    Gone,
}

/// The device's code-comparison requests that wait for an answer.
#[derive(Clone, Debug, Default)]
pub struct SasPending {
    requests: Vec<PendingSasRequest>,
}

impl SasPending {
    /// Opens a request. It shows nothing until the client's first poll.
    pub fn start(&mut self, label: &str, commitment_hex: &str, now_unix: u64) -> Result<SasChallenge, PairError> {
        let commitment = lower_hex(commitment_hex, 64..=64).ok_or(PairError::BadNonce)?;
        self.requests.retain(|r| !r.expired(now_unix));
        if self.requests.len() >= MAX_PENDING_SAS {
            return Err(PairError::TooManyPending);
        }
        let challenge = SasChallenge { request_id: to_hex(&random::<16>()?), server_nonce: to_hex(&random::<16>()?) };
        self.requests.push(PendingSasRequest {
            request_id: challenge.request_id.clone(),
            label: clean_label(label),
            commitment,
            server_nonce: challenge.server_nonce.clone(),
            created_unix: now_unix,
            code: None,
            approved: false,
        });
        Ok(challenge)
    }

    /// The requests to ask the person about, oldest first, each with its code.
    pub fn prompts(&self, now_unix: u64) -> impl Iterator<Item = (&PendingSasRequest, [u8; 6])> {
        self.requests
            .iter()
            .filter(move |r| !r.approved && !r.expired(now_unix))
            .filter_map(|r| Some((r, r.code?)))
    }

    /// A client's poll, checked against this device's own certificate fingerprint. The
    /// token is made here, on collection, so an approval nobody collects leaves nothing
    /// behind.
    pub fn poll(
        &mut self,
        request_id: &str,
        client_nonce_hex: &str,
        cert_sha256_hex: &str,
        now_unix: u64,
        registry: &mut ClientRegistry,
    ) -> Result<SasPoll, PairError> {
        self.requests.retain(|r| !r.expired(now_unix));
        let Some(index) = self.requests.iter().position(|r| r.request_id == request_id) else {
            return Ok(SasPoll::Gone);
        };
        let request = &mut self.requests[index];
        let commitment = compute_client_commitment(client_nonce_hex)?;
        if !constant_time_eq(commitment.as_bytes(), request.commitment.as_bytes()) {
            return Err(PairError::BadNonce);
        }
        request.code = Some(compute_sas_code(client_nonce_hex, &request.server_nonce, cert_sha256_hex)?);
        if !request.approved {
            return Ok(SasPoll::Waiting);
        }
        let (client, token) = registry.issue_client(&request.label, now_unix)?;
        self.requests.remove(index);
        Ok(SasPoll::Paired(client, token))
    }

    /// The person tapped Allow. False when there is no such request to allow any more.
    pub fn approve(&mut self, request_id: &str, now_unix: u64) -> bool {
        let request = self
            .requests
            .iter_mut()
            .find(|r| r.request_id == request_id && r.code.is_some() && !r.expired(now_unix));
        request.map(|r| r.approved = true).is_some()
    }

    /// The person tapped Deny.
    pub fn deny(&mut self, request_id: &str) -> bool {
        let before = self.requests.len();
        self.requests.retain(|r| r.request_id != request_id);
        self.requests.len() != before
    }
}

/// The PIN of the **QR code flow**, and only of that one. The client reads the PIN and
/// the certificate fingerprint from the QR code and must check
/// [`PairUri::matches_cert`](crate::uri::PairUri::matches_cert) on the certificate it
/// sees **before** it sends [`compute_pair_proof`]. Put 32 hex digits (128 bits) of the
/// fingerprint in the URI.
///
/// Never use it for a PIN that a person types: a PIN has a million values, so an
/// attacker who is sent a proof recovers the PIN from it offline. Use [`SasPending`]
/// when there is no QR code.
///
/// One PIN shown on the device. It admits one client, or dies after
/// [`MAX_PIN_ATTEMPTS`] wrong proofs or [`PIN_TTL_SECS`].
///
/// Start a new session only when the person at the device asks for one: a device that
/// restarts it by itself after a lockout gives a guesser unlimited attempts.
#[derive(Clone)]
pub struct PinSession {
    pin: [u8; 6],
    created_unix: u64,
    expires_unix: u64,
    attempts_used: u8,
    active: bool,
}

impl PinSession {
    pub fn start(now_unix: u64) -> Result<Self, PairError> {
        // Rejection sampling: only whole multiples of a million, so every PIN is as likely.
        const ZONE: u32 = u32::MAX - u32::MAX % 1_000_000;
        loop {
            let n = u32::from_le_bytes(random()?);
            if n < ZONE {
                return Ok(Self::start_with_pin(six_digits(u64::from(n)), now_unix));
            }
        }
    }

    /// A session with a chosen PIN, for tests.
    pub fn start_with_pin(pin: [u8; 6], now_unix: u64) -> Self {
        Self {
            pin,
            created_unix: now_unix,
            expires_unix: now_unix.saturating_add(PIN_TTL_SECS),
            attempts_used: 0,
            active: true,
        }
    }

    pub fn pin(&self) -> &[u8; 6] {
        &self.pin
    }

    pub fn attempts_used(&self) -> u8 {
        self.attempts_used
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Seconds the PIN still works; 0 once it cannot. A clock set back to before the
    /// start counts as expired.
    pub fn remaining_secs(&self, now_unix: u64) -> u64 {
        if !self.active || now_unix < self.created_unix {
            return 0;
        }
        self.expires_unix.saturating_sub(now_unix)
    }

    /// Checks a client's proof against this device's own certificate fingerprint. A
    /// match ends the session, so the PIN works once.
    pub fn verify_and_consume(
        &mut self,
        now_unix: u64,
        client_nonce_hex: &str,
        cert_sha256_hex: &str,
        proof_hex: &str,
    ) -> Result<(), PairReject> {
        if self.attempts_used >= MAX_PIN_ATTEMPTS {
            return Err(PairReject::LockedOut);
        }
        if !self.active {
            return Err(PairReject::Inactive);
        }
        if self.remaining_secs(now_unix) == 0 {
            self.active = false;
            return Err(PairReject::Expired);
        }
        let expected = compute_pair_proof(&self.pin, client_nonce_hex, cert_sha256_hex)
            .map_err(|_| PairReject::BadRequest)?;
        if constant_time_eq(expected.as_bytes(), proof_hex.to_ascii_lowercase().as_bytes()) {
            self.active = false;
            return Ok(());
        }
        self.attempts_used += 1;
        if self.attempts_used >= MAX_PIN_ATTEMPTS {
            self.active = false;
            return Err(PairReject::LockedOutRotated);
        }
        Err(PairReject::BadProof)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairedClient {
    pub id: String,
    pub label: String,
    /// SHA-256 of the bearer token's hex text. The token itself is never stored.
    pub token_sha256: String,
    pub created_unix: u64,
    pub last_seen_unix: u64,
}

/// The clients a device admits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClientRegistry {
    clients: Vec<PairedClient>,
}

impl ClientRegistry {
    pub fn clients(&self) -> &[PairedClient] {
        &self.clients
    }

    /// Admits a client and returns it with its 256-bit bearer token, which exists only
    /// in the return value.
    pub fn issue_client(&mut self, label: &str, now_unix: u64) -> Result<(PairedClient, String), PairError> {
        let token = to_hex(&random::<32>()?);
        let client = PairedClient {
            id: to_hex(&random::<8>()?),
            label: clean_label(label),
            token_sha256: to_hex(&sha256_hash(token.as_bytes())),
            created_unix: now_unix,
            last_seen_unix: now_unix,
        };
        self.clients.push(client.clone());
        Ok((client, token))
    }

    /// The client holding `bearer_hex`, marked as seen now.
    pub fn authorize(&mut self, bearer_hex: &str, now_unix: u64) -> Option<&PairedClient> {
        let token = lower_hex(bearer_hex, 64..=64)?;
        let hash = to_hex(&sha256_hash(token.as_bytes()));
        // Every entry is compared, so the time does not tell which one matched.
        let mut found = None;
        for (index, client) in self.clients.iter().enumerate() {
            if constant_time_eq(client.token_sha256.as_bytes(), hash.as_bytes()) {
                found = Some(index);
            }
        }
        let client = &mut self.clients[found?];
        client.last_seen_unix = now_unix;
        Some(client)
    }

    pub fn revoke_client(&mut self, id: &str) -> bool {
        let before = self.clients.len();
        self.clients.retain(|c| c.id != id);
        self.clients.len() != before
    }

    pub fn revoke_all(&mut self) {
        self.clients.clear();
    }

    pub fn to_json(&self) -> String {
        let time = |t: u64| Value::Int(i64::try_from(t).unwrap_or(i64::MAX));
        let clients = self.clients.iter().map(|c| {
            obj(vec![
                ("id", s(c.id.as_str())),
                ("label", s(c.label.as_str())),
                ("token_sha256", s(c.token_sha256.as_str())),
                ("created_unix", time(c.created_unix)),
                ("last_seen_unix", time(c.last_seen_unix)),
            ])
        });
        obj(vec![
            ("version", Value::Int(i64::from(REGISTRY_VERSION))),
            ("clients", Value::Arr(clients.collect())),
        ])
        .to_json()
    }

    pub fn from_json(bytes: &[u8]) -> Result<Self, PairError> {
        let root = parse(bytes).map_err(|_| PairError::BadRegistry)?;
        if root.get("version").and_then(Value::as_u64) != Some(u64::from(REGISTRY_VERSION)) {
            return Err(PairError::BadRegistry);
        }
        let client = |v: &Value| {
            let text = |key| v.get(key).and_then(Value::as_str);
            let number = |key| v.get(key).and_then(Value::as_u64);
            Some(PairedClient {
                id: text("id")?.to_string(),
                label: text("label")?.to_string(),
                token_sha256: lower_hex(text("token_sha256")?, 64..=64)?,
                created_unix: number("created_unix")?,
                last_seen_unix: number("last_seen_unix")?,
            })
        };
        let clients = root
            .get("clients")
            .and_then(Value::as_arr)
            .and_then(|list| list.iter().map(client).collect::<Option<Vec<_>>>())
            .ok_or(PairError::BadRegistry)?;
        Ok(Self { clients })
    }

    /// The registry in `path`; empty when there is no file yet. A damaged file is an
    /// error, so it is not silently replaced by an empty one.
    pub fn load_file(path: &Path) -> Result<Self, PairError> {
        match std::fs::read(path) {
            Ok(bytes) => Self::from_json(&bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(PairError::Io(e.kind())),
        }
    }

    /// Replaces `path` atomically with a file only its owner can read (unix 0600).
    pub fn save_file_atomic(&self, path: &Path) -> Result<(), PairError> {
        write_private(path, self.to_json().as_bytes()).map_err(|e| PairError::Io(e.kind()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CERT: &str = "a1b2c3d4e5f607180000000000000000000000000000000000000000000000ff";
    const NONCE: &str = "000102030405060708090a0b0c0d0e0f";

    #[test]
    fn pin_text_and_proof() {
        assert_eq!(normalize_pin(" 482-917 "), Some(*b"482917"));
        for bad in ["48291", "4829170", "48291a", "４８２９１７", ""] {
            assert_eq!(normalize_pin(bad), None, "{bad}");
        }
        assert_eq!(format_pin(b"482917"), "482 917");

        let proof = compute_pair_proof(b"482917", NONCE, CERT).unwrap();
        let message = format!("makepad-device-pair-v1\0{NONCE}\0{CERT}");
        assert_eq!(proof, to_hex(&hmac_sha256(b"482917", message.as_bytes())));
        assert_eq!(compute_pair_proof(b"482917", &NONCE.to_uppercase(), &CERT.to_uppercase()).unwrap(), proof);
        let other_cert = "0".repeat(64);
        assert_ne!(compute_pair_proof(b"482917", NONCE, &other_cert).unwrap(), proof);
        assert_eq!(compute_pair_proof(b"482917", "abcd", CERT), Err(PairError::BadNonce));
        assert_eq!(compute_pair_proof(b"482917", NONCE, "zz"), Err(PairError::BadFingerprint));
        assert_eq!(new_client_nonce().unwrap().len(), 32);
    }

    #[test]
    fn a_session_admits_once_locks_out_and_expires() {
        let good = compute_pair_proof(b"482917", NONCE, CERT).unwrap();
        let bad = compute_pair_proof(b"000000", NONCE, CERT).unwrap();

        let mut session = PinSession::start_with_pin(*b"482917", 1000);
        assert_eq!(session.remaining_secs(1100), 200);
        assert_eq!(session.verify_and_consume(1001, "", CERT, &good), Err(PairReject::BadRequest));
        assert_eq!(session.verify_and_consume(1001, NONCE, CERT, &bad), Err(PairReject::BadProof));
        assert_eq!(session.verify_and_consume(1002, NONCE, CERT, &good.to_uppercase()), Ok(()));
        assert_eq!(session.attempts_used(), 1);
        assert_eq!(session.verify_and_consume(1003, NONCE, CERT, &good), Err(PairReject::Inactive));

        let mut session = PinSession::start_with_pin(*b"482917", 1000);
        assert_eq!(session.verify_and_consume(1001, NONCE, CERT, &bad), Err(PairReject::BadProof));
        assert_eq!(session.verify_and_consume(1001, NONCE, CERT, ""), Err(PairReject::BadProof));
        assert_eq!(session.verify_and_consume(1001, NONCE, CERT, &bad), Err(PairReject::LockedOutRotated));
        assert_eq!(session.verify_and_consume(1001, NONCE, CERT, &good), Err(PairReject::LockedOut));

        for now in [1000 + PIN_TTL_SECS, 999] {
            let mut session = PinSession::start_with_pin(*b"482917", 1000);
            assert_eq!(session.verify_and_consume(now, NONCE, CERT, &good), Err(PairReject::Expired));
            assert!(!session.is_active());
        }

        let session = PinSession::start(5).unwrap();
        assert!(session.pin().iter().all(u8::is_ascii_digit) && session.remaining_secs(5) == PIN_TTL_SECS);
    }

    #[test]
    fn both_sides_get_the_same_code_only_with_the_same_certificate() {
        let server = "f0e0d0c0b0a090807060504030201000";
        let code = compute_sas_code(NONCE, server, CERT).unwrap();
        let message = format!("makepad-device-pair-sas-v2\0{NONCE}\0{server}\0{CERT}");
        let hash = sha256_hash(message.as_bytes());
        let n = u64::from_be_bytes(hash[..8].try_into().unwrap()) % 1_000_000;
        assert_eq!(code.as_slice(), format!("{n:06}").as_bytes());
        assert_eq!(compute_sas_code(&NONCE.to_uppercase(), &server.to_uppercase(), &CERT.to_uppercase()), Ok(code));
        assert_ne!(compute_sas_code(NONCE, server, &"0".repeat(64)), Ok(code));
        assert_eq!(compute_sas_code("abcd", server, CERT), Err(PairError::BadNonce));
        assert_eq!(compute_sas_code(NONCE, "zz", CERT), Err(PairError::BadNonce));
        assert_eq!(compute_sas_code(NONCE, server, "ab"), Err(PairError::BadFingerprint));
        assert_eq!(six_digits(1_000_042), *b"000042");

        let session = SasSession::start().unwrap();
        let commitment = session.commitment().unwrap();
        let (nonce, shown) = session.reveal(server, CERT).unwrap();
        assert_eq!(compute_client_commitment(&nonce), Ok(commitment));
        assert_eq!(compute_sas_code(&nonce, server, CERT), Ok(shown));
    }

    #[test]
    fn a_request_is_paired_once_and_only_after_allow() {
        let commitment = compute_client_commitment(NONCE).unwrap();
        let mut registry = ClientRegistry::default();
        let mut pending = SasPending::default();
        let first = pending.start("lap\u{202e}top", &commitment, 1000).unwrap();
        let id = first.request_id.as_str();
        assert_eq!((id.len(), first.server_nonce.len()), (32, 32));

        // Nothing to compare or allow before the client reveals the committed nonce.
        assert!(pending.prompts(1000).next().is_none() && !pending.approve(id, 1000));
        let other = "f".repeat(32);
        assert_eq!(pending.poll(id, &other, CERT, 1001, &mut registry), Err(PairError::BadNonce));
        assert!(pending.prompts(1001).next().is_none());

        assert_eq!(pending.poll(id, NONCE, CERT, 1001, &mut registry), Ok(SasPoll::Waiting));
        let code = compute_sas_code(NONCE, &first.server_nonce, CERT).unwrap();
        let prompts: Vec<_> = pending.prompts(1001).map(|(r, code)| (r.request_id(), r.label(), code)).collect();
        assert_eq!(prompts, [(id, "laptop", code)]);
        assert!(registry.clients().is_empty());

        assert!(pending.approve(id, 1002));
        assert!(pending.prompts(1002).next().is_none());
        let Ok(SasPoll::Paired(client, token)) = pending.poll(id, NONCE, CERT, 1003, &mut registry) else {
            panic!("not paired");
        };
        assert_eq!(registry.authorize(&token, 1004).map(|c| c.id.clone()), Some(client.id));
        assert_eq!(pending.poll(id, NONCE, CERT, 1004, &mut registry), Ok(SasPoll::Gone));
        assert_eq!(registry.clients().len(), 1);
    }

    #[test]
    fn denied_expired_and_surplus_requests_pair_nothing() {
        let commitment = compute_client_commitment(NONCE).unwrap();
        let mut registry = ClientRegistry::default();
        let mut pending = SasPending::default();
        assert_eq!(pending.start("x", "ab", 1000), Err(PairError::BadNonce));

        let denied = pending.start("x", &commitment, 1000).unwrap().request_id;
        assert_eq!(pending.poll(&denied, NONCE, CERT, 1000, &mut registry), Ok(SasPoll::Waiting));
        assert!(pending.deny(&denied) && !pending.deny(&denied) && !pending.approve(&denied, 1000));
        assert_eq!(pending.poll(&denied, NONCE, CERT, 1000, &mut registry), Ok(SasPoll::Gone));

        // Allowed but collected too late, or with the clock set back.
        for late in [1000 + SAS_TTL_SECS, 999] {
            let id = pending.start("x", &commitment, 1000).unwrap().request_id;
            assert_eq!(pending.poll(&id, NONCE, CERT, 1000, &mut registry), Ok(SasPoll::Waiting));
            assert!(!pending.approve(&id, late) && pending.approve(&id, 1000));
            assert_eq!(pending.poll(&id, NONCE, CERT, late, &mut registry), Ok(SasPoll::Gone));
        }

        for _ in 0..MAX_PENDING_SAS {
            pending.start("x", &commitment, 2000).unwrap();
        }
        let full = 2000 + SAS_TTL_SECS - 1;
        assert_eq!(pending.start("x", &commitment, full), Err(PairError::TooManyPending));
        assert!(pending.start("x", &commitment, full + 1).is_ok());
        assert!(registry.clients().is_empty());
    }

    #[test]
    fn registry_keeps_hashes_and_survives_a_round_trip() {
        let mut registry = ClientRegistry::default();
        let (laptop, token) = registry.issue_client("  lap\ntop \"quoted\" ", 10).unwrap();
        let (agent, other) = registry.issue_client("", 11).unwrap();
        assert_eq!((laptop.label.as_str(), agent.label.as_str()), ("laptop \"quoted\"", "client"));
        assert_eq!(token.len(), 64);
        assert!(!registry.to_json().contains(&token));
        assert_eq!(registry.authorize(&token.to_uppercase(), 20).map(|c| c.last_seen_unix), Some(20));
        assert!(registry.authorize(&"0".repeat(64), 21).is_none());
        assert!(registry.authorize(&laptop.token_sha256, 21).is_none());

        let path = std::env::temp_dir().join(format!("makepad-device-pair-{}.json", laptop.id));
        assert_eq!(ClientRegistry::load_file(&path), Ok(ClientRegistry::default()));
        registry.save_file_atomic(&path).unwrap();
        let loaded = ClientRegistry::load_file(&path);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::remove_file(&path).unwrap();
        assert_eq!(loaded.as_ref(), Ok(&registry));

        assert!(registry.revoke_client(&laptop.id) && !registry.revoke_client(&laptop.id));
        assert!(registry.authorize(&token, 30).is_none() && registry.authorize(&other, 30).is_some());
        registry.revoke_all();
        assert!(registry.clients().is_empty());
        for bad in ["", "{}", "{\"version\":2,\"clients\":[]}", "{\"version\":1,\"clients\":[{}]}"] {
            assert_eq!(ClientRegistry::from_json(bad.as_bytes()), Err(PairError::BadRegistry), "{bad}");
        }
    }
}
