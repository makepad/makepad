//! The sealed rendezvous notes and the ICE-lite host's outgoing STUN indications.
//!
//! A mailbox that both ends can reach holds a 100-byte note a slot, for seconds, in memory. The
//! host leaves a "here" (its address) and waits; the browser posts a "knock" (its own) and gets
//! the here. Both are sealed under keys of the link's secret: the mailbox learns nothing.

use crate::invite::{wipe, Derived};
use makepad_network::p2p::{gcm::Gcm128, portmap::is_public_v4, stun};
use std::{collections::VecDeque, io, net::{Ipv4Addr, SocketAddrV4}};

pub const NOTE_LEN: usize = 100;
pub const MAX_CANDIDATES: usize = 3;
/// The bytes of a note before it is sealed.
pub const PLAIN_LEN: usize = 72;
const NONCES: usize = 512;
/// How far a knock's time may lie from the host's clock.
pub const KNOCK_FRESH_S: u64 = 120;
// A knock holds its Unix seconds here, after the room for three candidates.
const AT: std::ops::Range<usize> = 20..28;

pub struct KnockKeys {
    pub slot: [u8; 16],
    key: [u8; 16],
}

impl Drop for KnockKeys {
    fn drop(&mut self) {
        wipe(&mut self.slot);
        wipe(&mut self.key);
    }
}

impl KnockKeys {
    pub fn new(derived: &Derived) -> Self { Self::at(derived.knock_slot, derived.knock_key) }

    /// One slot of a key that a product derives itself, such as one that moves by the hour.
    pub fn at(slot: [u8; 16], key: [u8; 16]) -> Self { Self { slot, key } }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Knock {
    pub candidates: Vec<SocketAddrV4>,
    /// When the browser sealed it, in Unix seconds.
    pub at_s: u64,
}

impl Knock {
    pub fn fresh(&self, now_s: u64) -> bool { now_s.abs_diff(self.at_s) <= KNOCK_FRESH_S }

    pub fn public_candidates(&self) -> bool { public_candidates(&self.candidates) }
}

/// Whether these are addresses a host may send to because a note names them.
pub fn public_candidates(candidates: &[SocketAddrV4]) -> bool {
    (1..=MAX_CANDIDATES).contains(&candidates.len()) && candidates.iter().all(|addr| public_endpoint(*addr))
}

#[derive(Debug, PartialEq, Eq)]
pub struct Here {
    pub public: SocketAddrV4,
    pub lan: Option<SocketAddrV4>,
    pub knock: bool,
    pub at_ms: u64,
}

impl Here {
    fn has_ports(&self) -> bool {
        self.public.port() != 0 && !self.lan.is_some_and(|addr| addr.port() == 0)
    }
}

fn write_addr(out: &mut [u8], addr: SocketAddrV4) {
    out[..4].copy_from_slice(&addr.ip().octets());
    out[4..].copy_from_slice(&addr.port().to_be_bytes());
}

fn read_addr(bytes: &[u8]) -> SocketAddrV4 {
    let ip: [u8; 4] = bytes[..4].try_into().unwrap();
    SocketAddrV4::new(Ipv4Addr::from(ip), u16::from_be_bytes([bytes[4], bytes[5]]))
}

pub(crate) fn aad(slot: &[u8; 16], direction: u8) -> [u8; 17] {
    let mut bytes = [direction; 17];
    bytes[..16].copy_from_slice(slot);
    bytes
}

/// Seals a note's bytes to its slot and direction: `k` for a knock, `h` for a here.
pub fn seal(keys: &KnockKeys, direction: u8, plain: &[u8; PLAIN_LEN], nonce: [u8; 12])
    -> io::Result<[u8; NOTE_LEN]> {
    let mut note = [0; NOTE_LEN];
    note[..12].copy_from_slice(&nonce);
    note[12..].copy_from_slice(&Gcm128::new(&keys.key)?.seal(&nonce, &aad(&keys.slot, direction), plain)?);
    Ok(note)
}

pub fn open(keys: &KnockKeys, direction: u8, note: &[u8; NOTE_LEN]) -> Option<[u8; PLAIN_LEN]> {
    Gcm128::new(&keys.key).ok()?.open(note[..12].try_into().unwrap(), &aad(&keys.slot, direction), &note[12..])?.try_into().ok()
}

pub fn seal_knock(keys: &KnockKeys, knock: &Knock, nonce: [u8; 12]) -> io::Result<[u8; NOTE_LEN]> {
    seal(keys, b'k', &write_knock(knock)?, nonce)
}

pub fn open_knock(keys: &KnockKeys, note: &[u8; NOTE_LEN]) -> Option<Knock> { read_knock(open(keys, b'k', note)?) }

/// A knock's bytes before they are sealed.
pub fn write_knock(knock: &Knock) -> io::Result<[u8; PLAIN_LEN]> {
    if !(1..=MAX_CANDIDATES).contains(&knock.candidates.len()) { return Err(io::ErrorKind::InvalidInput.into()) }
    let mut plain = [0; PLAIN_LEN];
    plain[0] = 2;
    plain[1] = knock.candidates.len() as u8;
    for (out, &addr) in plain[2..].chunks_exact_mut(6).zip(&knock.candidates) { write_addr(out, addr) }
    plain[AT].copy_from_slice(&knock.at_s.to_be_bytes());
    Ok(plain)
}

pub fn read_knock(mut plain: [u8; PLAIN_LEN]) -> Option<Knock> {
    if plain[0] != 2 { return None }
    let at_s = u64::from_be_bytes(plain[AT].try_into().unwrap());
    plain[AT].fill(0); // the rest of the padding must be zero
    let count = usize::from(plain[1]);
    if !(1..=MAX_CANDIDATES).contains(&count) { return None }
    let (addresses, padding) = plain[2..].split_at(6 * count);
    if padding.iter().any(|&b| b != 0) { return None }
    Some(Knock { candidates: addresses.chunks_exact(6).map(read_addr).collect(), at_s })
}

pub fn seal_here(keys: &KnockKeys, here: &Here, nonce: [u8; 12]) -> io::Result<[u8; NOTE_LEN]> {
    if !here.has_ports() { return Err(io::ErrorKind::InvalidInput.into()) }
    let mut plain = [0; PLAIN_LEN];
    plain[0] = 1;
    plain[1] = u8::from(here.lan.is_some()) | (u8::from(here.knock) << 1);
    write_addr(&mut plain[2..8], here.public);
    plain[8..16].copy_from_slice(&here.at_ms.to_be_bytes());
    if let Some(lan) = here.lan { write_addr(&mut plain[16..22], lan) }
    seal(keys, b'h', &plain, nonce)
}

pub fn open_here(keys: &KnockKeys, note: &[u8; NOTE_LEN]) -> Option<Here> {
    let plain = open(keys, b'h', note)?;
    if plain[0] != 1 || plain[1] & !3 != 0 || plain[22..].iter().any(|&b| b != 0) { return None }
    let lan = if plain[1] & 1 != 0 { Some(read_addr(&plain[16..22])) } else {
        if plain[16..22] != [0; 6] { return None }
        None
    };
    let here = Here { public: read_addr(&plain[2..8]), at_ms: u64::from_be_bytes(plain[8..16].try_into().unwrap()),
        lan, knock: plain[1] & 2 != 0 };
    here.has_ports().then_some(here)
}

/// The host's request: hold these notes for whoever knocks, and wait for one. One to four
/// groups, each of one to three slots.
pub fn wait_body(groups: &[(Vec<[u8; 16]>, [u8; NOTE_LEN])]) -> Vec<u8> {
    assert!((1..=4).contains(&groups.len()));
    let mut body = vec![b'W', groups.len() as u8];
    for (slots, note) in groups {
        assert!((1..=3).contains(&slots.len()));
        body.push(slots.len() as u8);
        for slot in slots { body.extend_from_slice(slot) }
        body.extend_from_slice(note);
    }
    body
}

pub fn read_wait_reply(body: &[u8]) -> Option<([u8; 16], [u8; NOTE_LEN])> {
    let (slot, note) = body.split_first_chunk::<16>()?;
    Some((*slot, note.try_into().ok()?))
}

#[derive(Default)]
pub struct Seen(VecDeque<[u8; 12]>);

impl Seen {
    pub fn remember(&mut self, nonce: [u8; 12]) -> bool {
        if self.0.contains(&nonce) { return false }
        if self.0.len() == NONCES { self.0.pop_front(); }
        self.0.push_back(nonce);
        true
    }
}

pub fn public_endpoint(addr: SocketAddrV4) -> bool {
    addr.port() >= 1024 && is_public_v4(*addr.ip())
}

/// A browser's request: post this note, and get the host's if it is there.
pub fn post_body(slot: &[u8; 16], note: &[u8; NOTE_LEN]) -> Vec<u8> {
    [b"K", slot.as_slice(), note.as_slice()].concat()
}

pub struct Burst {
    candidates: Vec<SocketAddrV4>,
    transaction: [u8; 12],
    started: u64,
    sent: u8,
}

impl Burst {
    pub fn new(candidates: &[SocketAddrV4], random: [u8; 12], now_ms: u64) -> Burst {
        Burst { candidates: candidates.to_vec(), transaction: random, started: now_ms, sent: 0 }
    }

    pub fn next_wake(&self) -> Option<u64> {
        let offset = match self.sent {
            0..=2 => u64::from(self.sent) * 20,
            3..=22 => u64::from(self.sent - 2) * 500,
            _ => return None,
        };
        self.started.checked_add(offset)
    }

    pub fn poll(&mut self, now_ms: u64) -> Vec<(SocketAddrV4, Vec<u8>)> {
        if now_ms.saturating_sub(self.started) > 10_000 { self.stop() }
        if !self.next_wake().is_some_and(|due| due <= now_ms) { return Vec::new() }
        // Missed beats expire. Waking late sends at most one datagram per candidate.
        while self.next_wake().is_some_and(|due| due <= now_ms) { self.sent += 1 }
        self.candidates.iter().enumerate().map(|(i, &to)| {
            let mut transaction = self.transaction;
            transaction[11] ^= (usize::from(self.sent - 1) * MAX_CANDIDATES + i) as u8;
            (to, stun::binding_indication(&transaction))
        }).collect()
    }

    pub fn stop(&mut self) { self.sent = 23 }
}
