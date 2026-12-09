//! TLS 1.3 resumption tickets, their single-use client cache, and PSK binders.
#![forbid(unsafe_code)]

use super::*;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const EXT_PRE_SHARED_KEY: u16 = 41;
pub const MAX_TICKET_LIFETIME_SECS: u32 = 604_800;
pub const MAX_CACHED_ORIGINS: usize = 64;
pub const MAX_TICKETS_PER_ORIGIN: usize = 2;
pub const MAX_TICKET_BYTES: usize = 16 * 1024;

#[derive(Clone)]
pub struct TlsSessionTicket {
    pub ticket: Vec<u8>,
    pub psk: HashBuf,
    pub suite: TlsCipherSuite,
    pub age_add: u32,
    pub lifetime_secs: u32,
    pub received_at: Instant,
    pub alpn: Option<Vec<u8>>,
}

impl TlsSessionTicket {
    pub fn usable(&self) -> bool {
        self.usable_at(Instant::now())
    }

    fn usable_at(&self, now: Instant) -> bool {
        let lifetime = Duration::from_secs(self.lifetime_secs.min(MAX_TICKET_LIFETIME_SECS).into());
        !self.ticket.is_empty() && self.ticket.len() <= MAX_TICKET_BYTES
            && self.psk.as_slice().len() == self.suite.hash_len()
            && now.saturating_duration_since(self.received_at) < lifetime
    }

    /// Retain the newest usable tickets while the socket owner is processing records.
    pub fn queue(self, pending: &mut Vec<Self>) {
        if self.usable() {
            pending.retain(|t| t.ticket != self.ticket);
            if pending.len() == MAX_TICKETS_PER_ORIGIN { pending.remove(0); }
            pending.push(self);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TlsSessionKey {
    pub host: String,
    pub port: u16,
    pub profile: TlsHelloProfile,
    pub verify_tag: [u8; 32],
}

impl TlsSessionKey {
    /// Automatic resumption is scoped to the verified name and the exact trust policy.
    pub fn for_config(host: &str, port: u16, cfg: &TlsClientConfig) -> Option<Self> {
        if !cfg.server_name.as_deref()?.eq_ignore_ascii_case(host) { return None; }
        let verify_tag = match &cfg.verify {
            TlsVerifyMode::WebPki { roots, now_utc_secs: None } if Arc::ptr_eq(roots, &mozilla_roots()) =>
                crypto::sha256(b"TLS resumption: embedded WebPKI"),
            // Custom trust stores and overridden verification times have no stable cache identity.
            TlsVerifyMode::WebPki { .. } => return None,
            TlsVerifyMode::PinnedSha256(pin) => crypto::sha256(&[b"TLS resumption: leaf pin".as_slice(), pin].concat()),
            TlsVerifyMode::InsecureSkipVerify => crypto::sha256(b"TLS resumption: insecure"),
        };
        Some(Self { host: host.to_ascii_lowercase(), port, profile: cfg.hello_profile, verify_tag })
    }
}

#[derive(Default)]
pub struct TlsSessionCache {
    inner: Mutex<HashMap<TlsSessionKey, VecDeque<TlsSessionTicket>>>,
}

impl TlsSessionCache {
    pub fn new() -> Self { Self::default() }

    pub fn take(&self, key: &TlsSessionKey) -> Option<TlsSessionTicket> {
        self.take_at(key, Instant::now())
    }

    pub(super) fn take_at(&self, key: &TlsSessionKey, now: Instant) -> Option<TlsSessionTicket> {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let tickets = map.get_mut(key)?;
        tickets.retain(|t| t.usable_at(now));
        let ticket = tickets.pop_back();
        if tickets.is_empty() { map.remove(key); }
        ticket
    }

    pub fn put(&self, key: TlsSessionKey, ticket: TlsSessionTicket) {
        if !ticket.usable() { return; }
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_CACHED_ORIGINS && !map.contains_key(&key) {
            let oldest = map.iter().min_by_key(|(_, ts)| ts.back().map(|t| t.received_at))
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest { map.remove(&oldest); }
        }
        let tickets = map.entry(key).or_default();
        tickets.retain(|t| t.ticket != ticket.ticket && t.usable());
        // Two connections may hand their tickets in after different read delays.
        let pos = tickets.partition_point(|t| t.received_at <= ticket.received_at);
        tickets.insert(pos, ticket);
        if tickets.len() > MAX_TICKETS_PER_ORIGIN { tickets.pop_front(); }
    }
}

pub fn derive_resumption_psk(master: &HashBuf, suite: TlsCipherSuite, nonce: &[u8]) -> HashBuf {
    let mut psk = [0; 48];
    let bytes = &mut psk[..suite.hash_len()];
    suite.hkdf_expand_label(master, "resumption", nonce, bytes);
    HashBuf::from_slice(bytes)
}

pub fn parse_new_session_ticket(
    body: &[u8], resumption_master_secret: &HashBuf, suite: TlsCipherSuite,
    alpn: Option<Vec<u8>>, now: Instant,
) -> Result<TlsSessionTicket, TlsError> {
    let mut r = Reader(body);
    let lifetime_secs = u32::from_be_bytes(r.take(4)?.try_into().unwrap());
    let age_add = u32::from_be_bytes(r.take(4)?.try_into().unwrap());
    let nonce = r.vec8()?;
    let ticket = r.vec16()?;
    if ticket.is_empty() { return Err(TlsError::DecodeError); }
    let mut exts = Reader(r.vec16()?);
    r.end()?;
    let mut seen = std::collections::HashSet::new();
    while !exts.done() {
        let kind = exts.u16()?;
        let data = exts.vec16()?;
        if !seen.insert(kind) { return Err(TlsError::IllegalParameter); }
        if kind == 42 && data.len() != 4 { return Err(TlsError::DecodeError); }
    }
    Ok(TlsSessionTicket {
        ticket: ticket.to_vec(), psk: derive_resumption_psk(resumption_master_secret, suite, nonce),
        suite, age_add, lifetime_secs, received_at: now, alpn,
    })
}

pub fn compute_psk_binder(
    ticket: &TlsSessionTicket, hrr_transcript_prefix: Option<&TranscriptHash>, partial_client_hello: &[u8],
) -> HashBuf {
    let suite = ticket.suite;
    let early = suite.hkdf_extract(HashBuf::zero(suite.hash_len()).as_slice(), ticket.psk.as_slice());
    let binder_key = suite.derive_secret(&early, "res binder", &suite.empty_hash());
    let mut transcript = hrr_transcript_prefix.cloned().unwrap_or_else(TranscriptHash::new);
    transcript.select_suite(suite);
    transcript.update(partial_client_hello);
    suite.finished_mac(&binder_key, &transcript.current_hash())
}

/// The complete final extension with the binder's exact wire length already reserved.
pub fn build_psk_extension(ticket: &TlsSessionTicket) -> Vec<u8> {
    let age = (ticket.received_at.elapsed().as_millis() as u32).wrapping_add(ticket.age_add);
    let mut ext = Vec::new();
    extension(&mut ext, EXT_PRE_SHARED_KEY, |m| {
        prefixed(m, 2, |m| {
            prefixed(m, 2, |m| m.extend_from_slice(&ticket.ticket));
            m.extend_from_slice(&age.to_be_bytes());
        });
        prefixed(m, 2, |m| prefixed(m, 1, |m| m.resize(m.len() + ticket.suite.hash_len(), 0)));
    });
    ext
}

/// Called on the complete handshake message including the type and uint24 length.
pub fn fill_psk_binder(ch: &mut [u8], ticket: &TlsSessionTicket, prefix: Option<&TranscriptHash>) {
    let start = ch.len() - ticket.suite.hash_len();
    let binder = compute_psk_binder(ticket, prefix, &ch[..start - 3]);
    ch[start..].copy_from_slice(binder.as_slice());
}

/// Verify the single-identity offer against a ticket independently held by the server.
pub fn verify_psk_offer(
    ticket: &TlsSessionTicket, prefix: Option<&TranscriptHash>, ch: &[u8], data: &[u8],
) -> Result<bool, TlsError> {
    let mut r = Reader(data);
    let mut identities = Reader(r.vec16()?);
    let id = identities.vec16()?;
    identities.take(4)?;
    identities.end()?;
    let binders_len = r.0.len();
    let mut binders = Reader(r.vec16()?);
    r.end()?;
    let binder = binders.vec8()?;
    binders.end()?;
    if id != ticket.ticket || !ticket.usable() { return Ok(false); }
    if !ch.ends_with(data) { return Err(TlsError::IllegalParameter); }
    let expected = compute_psk_binder(ticket, prefix, &ch[..ch.len() - binders_len]);
    if !crypto::constant_time_eq(binder, expected.as_slice()) { return Err(TlsError::DecryptError); }
    Ok(true)
}
