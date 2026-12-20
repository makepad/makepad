//! TLS 1.3 resumption tickets, their single-use client cache, and PSK binders.
#![forbid(unsafe_code)]

use super::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
    /// When it came by the wall clock: what a ticket kept across a restart is aged by.
    pub received_unix_ms: Option<u64>,
    pub alpn: Option<Vec<u8>>,
}

/// Milliseconds since the Unix epoch, by the wall clock.
pub fn unix_now_ms() -> Option<u64> {
    SystemTime::now().duration_since(UNIX_EPOCH).ok().and_then(|d| u64::try_from(d.as_millis()).ok())
}

fn take_bytes<'a>(input: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (head, rest) = input.split_at_checked(n)?;
    *input = rest;
    Some(head)
}

fn take_u16(input: &mut &[u8]) -> Option<u16> { Some(u16::from_be_bytes(take_bytes(input, 2)?.try_into().ok()?)) }
fn take_u32(input: &mut &[u8]) -> Option<u32> { Some(u32::from_be_bytes(take_bytes(input, 4)?.try_into().ok()?)) }
fn take_u64(input: &mut &[u8]) -> Option<u64> { Some(u64::from_be_bytes(take_bytes(input, 8)?.try_into().ok()?)) }

impl TlsSessionTicket {
    /// The ticket as a record that outlives the process, when its receipt has a wall-clock time.
    /// The record holds the resumption secret: keep it only in storage encrypted at rest.
    pub fn encode(&self) -> Option<Vec<u8>> {
        let received = self.received_unix_ms?;
        let alpn = self.alpn.as_deref().unwrap_or_default();
        if !self.usable() || alpn.len() > u8::MAX as usize { return None; }
        let mut out = Vec::with_capacity(64 + self.ticket.len());
        out.extend_from_slice(&(self.suite as u16).to_be_bytes());
        out.extend_from_slice(&self.age_add.to_be_bytes());
        out.extend_from_slice(&self.lifetime_secs.to_be_bytes());
        out.extend_from_slice(&received.to_be_bytes());
        out.push(self.psk.as_slice().len() as u8);
        out.extend_from_slice(self.psk.as_slice());
        out.push(u8::from(self.alpn.is_some()));
        out.push(alpn.len() as u8);
        out.extend_from_slice(alpn);
        out.extend_from_slice(&(self.ticket.len() as u16).to_be_bytes());
        out.extend_from_slice(&self.ticket);
        Some(out)
    }

    /// A kept ticket, aged by the wall clock at `now_unix_ms`. None when it has run out, when
    /// the clock went back since it came (its age would be a guess), or when the record is not
    /// one [`Self::encode`] wrote.
    pub fn decode(mut input: &[u8], now_unix_ms: u64) -> Option<Self> {
        let input = &mut input;
        let suite = TlsCipherSuite::from_u16(take_u16(input)?)?;
        let age_add = take_u32(input)?;
        let lifetime_secs = take_u32(input)?;
        let received = take_u64(input)?;
        let psk_len = take_bytes(input, 1)?[0] as usize;
        let psk = take_bytes(input, psk_len)?;
        let has_alpn = take_bytes(input, 1)?[0];
        let alpn_len = take_bytes(input, 1)?[0] as usize;
        let alpn = take_bytes(input, alpn_len)?;
        let ticket_len = take_u16(input)? as usize;
        let ticket = take_bytes(input, ticket_len)?;
        if !input.is_empty() || has_alpn > 1 || psk_len != suite.hash_len() { return None; }
        let elapsed = now_unix_ms.checked_sub(received)?;
        let lifetime_ms = u64::from(lifetime_secs.min(MAX_TICKET_LIFETIME_SECS)) * 1000;
        if elapsed >= lifetime_ms { return None; }
        let received_at = Instant::now().checked_sub(Duration::from_millis(elapsed))?;
        let ticket = Self {
            ticket: ticket.to_vec(), psk: HashBuf::from_slice(psk), suite, age_add, lifetime_secs, received_at,
            received_unix_ms: Some(received), alpn: (has_alpn == 1).then(|| alpn.to_vec()),
        };
        ticket.usable().then_some(ticket)
    }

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

    pub fn encode(&self) -> Vec<u8> {
        let host = &self.host.as_bytes()[..self.host.len().min(u8::MAX as usize)];
        let mut out = Vec::with_capacity(36 + host.len());
        out.push(host.len() as u8);
        out.extend_from_slice(host);
        out.extend_from_slice(&self.port.to_be_bytes());
        out.push(match self.profile { TlsHelloProfile::Safari => 0, TlsHelloProfile::Chromium => 1 });
        out.extend_from_slice(&self.verify_tag);
        out
    }

    pub fn decode(mut input: &[u8]) -> Option<Self> {
        let input = &mut input;
        let len = take_bytes(input, 1)?[0] as usize;
        let host = std::str::from_utf8(take_bytes(input, len)?).ok()?.to_owned();
        let port = take_u16(input)?;
        let profile = match take_bytes(input, 1)?[0] {
            0 => TlsHelloProfile::Safari,
            1 => TlsHelloProfile::Chromium,
            _ => return None,
        };
        let verify_tag = take_bytes(input, 32)?.try_into().ok()?;
        input.is_empty().then_some(Self { host, port, profile, verify_tag })
    }
}

type Watch = Box<dyn Fn() + Send + Sync>;

/// Single-use tickets by the session they resume. Every change, a ticket taken included, moves
/// its revision on and calls its watcher, so a store that keeps the tickets can follow.
#[derive(Default)]
pub struct TlsSessionCache {
    inner: Mutex<HashMap<TlsSessionKey, VecDeque<TlsSessionTicket>>>,
    revision: AtomicU64,
    watch: OnceLock<Watch>,
}

impl TlsSessionCache {
    pub fn new() -> Self { Self::default() }

    fn changed(&self) {
        self.revision.fetch_add(1, Ordering::AcqRel);
        if let Some(watch) = self.watch.get() { watch(); }
    }

    /// Moves on with every change.
    pub fn revision(&self) -> u64 { self.revision.load(Ordering::Acquire) }

    /// Calls `changed` after every change, outside the cache's lock. One watcher per cache:
    /// false when it already has one.
    pub fn watch(&self, changed: impl Fn() + Send + Sync + 'static) -> bool {
        self.watch.set(Box::new(changed)).is_ok()
    }

    /// The usable tickets of every session, oldest first.
    pub fn snapshot(&self) -> Vec<(TlsSessionKey, Vec<TlsSessionTicket>)> {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.iter().map(|(key, tickets)| (key.clone(), tickets.iter().filter(|t| t.usable()).cloned().collect::<Vec<_>>()))
            .filter(|(_, tickets)| !tickets.is_empty()).collect()
    }

    /// Drops the tickets of every session `keep` refuses.
    pub fn retain(&self, keep: impl Fn(&TlsSessionKey) -> bool) {
        let removed = {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let before = map.len();
            map.retain(|key, _| keep(key));
            before != map.len()
        };
        if removed { self.changed(); }
    }

    pub fn take(&self, key: &TlsSessionKey) -> Option<TlsSessionTicket> {
        self.take_at(key, Instant::now())
    }

    pub(super) fn take_at(&self, key: &TlsSessionKey, now: Instant) -> Option<TlsSessionTicket> {
        let ticket = {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let tickets = map.get_mut(key)?;
            tickets.retain(|t| t.usable_at(now));
            let ticket = tickets.pop_back();
            if tickets.is_empty() { map.remove(key); }
            ticket
        };
        if ticket.is_some() { self.changed(); }
        ticket
    }

    pub fn put(&self, key: TlsSessionKey, ticket: TlsSessionTicket) {
        if !ticket.usable() { return; }
        {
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
        self.changed();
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
        suite, age_add, lifetime_secs, received_at: now, received_unix_ms: unix_now_ms(), alpn,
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
