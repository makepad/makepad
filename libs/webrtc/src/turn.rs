//! Pure-Rust sans-IO TURN client over UDP (RFC 5766 / RFC 8656).
//! Supports `Allocate`, `401` long-term credential auth (`MD5(user:realm:pass)` + HMAC-SHA1),
//! `CreatePermission`, `ChannelBind` (`0x4000..=0x7FFF`), 4-byte `ChannelData` fast-path,
//! `Send`/`Data` indications, periodic `Refresh`, and SSRF peer target filtering.

use crate::ice_full::{is_target_allowed, IceSecurityPolicy};
use makepad_network::{
    digest::md5_hash,
    p2p::stun::{self, attr, hmac_sha1, Class, MAGIC_COOKIE},
    tls::os_random,
};
use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            bit += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

pub(crate) fn stun_crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0u32, |c, &b| CRC32_TABLE[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8))
}

pub(crate) fn stun_begin(method: u16, class: Class, tx: &[u8; 12], cap: usize) -> Vec<u8> {
    let class_bits = match class {
        Class::Request => 0x0000,
        Class::Indication => 0x0010,
        Class::Success => 0x0100,
        Class::Error => 0x0110,
    };
    let m = (method & 0x000f) | ((method & 0x0070) << 1) | ((method & 0x0f80) << 2);
    let mut pkt = Vec::with_capacity(cap);
    pkt.extend_from_slice(&(m | class_bits).to_be_bytes());
    pkt.extend_from_slice(&[0, 0]);
    pkt.extend_from_slice(&MAGIC_COOKIE.to_be_bytes());
    pkt.extend_from_slice(tx);
    pkt
}

pub(crate) fn stun_put_attr(pkt: &mut Vec<u8>, kind: u16, value: &[u8]) {
    let len = u16::try_from(value.len()).unwrap_or(u16::MAX);
    pkt.extend_from_slice(&kind.to_be_bytes());
    pkt.extend_from_slice(&len.to_be_bytes());
    pkt.extend_from_slice(&value[..usize::from(len)]);
    pkt.resize((pkt.len() + 3) & !3, 0);
    let body_len = pkt.len().saturating_sub(20).min(usize::from(u16::MAX)) as u16;
    pkt[2..4].copy_from_slice(&body_len.to_be_bytes());
}

pub(crate) fn stun_put_integrity(pkt: &mut Vec<u8>, key: &[u8]) {
    let offset = pkt.len();
    stun_put_attr(pkt, attr::MESSAGE_INTEGRITY, &[0u8; 20]);
    let mac = hmac_sha1(key, &[&pkt[..offset]]);
    if let Some(slot) = pkt.get_mut(offset + 4..offset + 24) {
        slot.copy_from_slice(&mac);
    }
}

pub(crate) fn stun_put_fingerprint(pkt: &mut Vec<u8>) {
    let offset = pkt.len();
    stun_put_attr(pkt, attr::FINGERPRINT, &[0u8; 4]);
    let fp = stun_crc32(&pkt[..offset]) ^ 0x5354_554e;
    if let Some(slot) = pkt.get_mut(offset + 4..offset + 8) {
        slot.copy_from_slice(&fp.to_be_bytes());
    }
}

pub(crate) fn stun_encode_xor_addr(tx: &[u8; 12], addr: SocketAddr) -> Vec<u8> {
    let port = addr.port() ^ (MAGIC_COOKIE >> 16) as u16;
    let cookie = MAGIC_COOKIE.to_be_bytes();
    match addr {
        SocketAddr::V4(v4) => {
            let mut out = vec![0, 1, (port >> 8) as u8, port as u8, 0, 0, 0, 0];
            for (i, b) in v4.ip().octets().iter().enumerate() { out[4 + i] = b ^ cookie[i]; }
            out
        }
        SocketAddr::V6(v6) => {
            let mut out = vec![0u8; 20];
            out[1] = 2;
            out[2..4].copy_from_slice(&port.to_be_bytes());
            for (i, b) in v6.ip().octets().iter().enumerate() {
                out[4 + i] = b ^ if i < 4 { cookie[i] } else { tx[i - 4] };
            }
            out
        }
    }
}

pub(crate) fn stun_decode_xor_addr(tx: &[u8; 12], value: &[u8]) -> Option<SocketAddr> {
    let hdr = value.get(..4)?;
    let port = u16::from_be_bytes([hdr[2], hdr[3]]) ^ (MAGIC_COOKIE >> 16) as u16;
    let cookie = MAGIC_COOKIE.to_be_bytes();
    match (hdr[1], value.len()) {
        (1, 8) => {
            let mut ip = [0u8; 4];
            for i in 0..4 { ip[i] = value[4 + i] ^ cookie[i]; }
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port))
        }
        (2, 20) => {
            let mut ip = [0u8; 16];
            for i in 0..16 { ip[i] = value[4 + i] ^ if i < 4 { cookie[i] } else { tx[i - 4] }; }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(ip)), port))
        }
        _ => None,
    }
}

pub(crate) fn stun_error_code(msg: &stun::Message) -> Option<u16> {
    let val = msg.get(attr::ERROR_CODE)?;
    if val.len() < 4 { return None; }
    Some(u16::from(val[2] & 0x07) * 100 + u16::from(val[3]))
}

pub const METHOD_ALLOCATE: u16 = 0x0003;
pub const METHOD_REFRESH: u16 = 0x0004;
pub const METHOD_SEND: u16 = 0x0006;
pub const METHOD_DATA: u16 = 0x0007;
pub const METHOD_CREATE_PERMISSION: u16 = 0x0008;
pub const METHOD_CHANNEL_BIND: u16 = 0x0009;

pub mod turn_attr {
    pub const CHANNEL_NUMBER: u16 = 0x000C;
    pub const LIFETIME: u16 = 0x000D;
    pub const XOR_PEER_ADDRESS: u16 = 0x0012;
    pub const DATA: u16 = 0x0013;
    pub const REALM: u16 = 0x0014;
    pub const NONCE: u16 = 0x0015;
    pub const XOR_RELAYED_ADDRESS: u16 = 0x0016;
    pub const REQUESTED_TRANSPORT: u16 = 0x0019;
}

const DEFAULT_LIFETIME_SECS: u32 = 600;
const REFRESH_LEAD_MS: u64 = 240_000;
const RETRANSMIT_MS: u64 = 500;
const MAX_RETRIES: u8 = 5;
const MIN_CHANNEL: u16 = 0x4000;
const MAX_CHANNEL: u16 = 0x7FFF;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnState {
    Idle,
    Allocating,
    Allocated(SocketAddr),
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnInput {
    /// Control response handled internally (Allocate / 401 / Permission / ChannelBind / Refresh).
    Control,
    /// Relayed payload arriving from `peer` via `ChannelData` or `Data` indication.
    PeerData { peer: SocketAddr, data: Vec<u8> },
    /// Allocation succeeded and produced a relayed transport address.
    Allocated(SocketAddr),
    /// Channel bound and ready for 4-byte `ChannelData` fast-path.
    ChannelBound { peer: SocketAddr, channel: u16 },
    /// Unrecognized or malformed packet ignored.
    Ignored,
}

#[derive(Clone, Debug)]
enum PendingKind {
    Allocate { authed: bool },
    Refresh { lifetime: u32 },
    CreatePermission { peer: SocketAddr },
    ChannelBind { peer: SocketAddr, channel: u16 },
}

#[derive(Clone, Debug)]
struct PendingTx {
    tx: [u8; 12],
    kind: PendingKind,
    packet: Vec<u8>,
    last_sent_ms: u64,
    retries: u8,
}

/// Pure-Rust sans-IO TURN UDP client.
pub struct TurnClient {
    server: SocketAddr,
    username: String,
    password: String,
    policy: IceSecurityPolicy,
    realm: Option<String>,
    nonce: Option<String>,
    key: Option<[u8; 16]>,
    state: TurnState,
    relayed_addr: Option<SocketAddr>,
    refresh_due_ms: Option<u64>,
    permissions: HashMap<SocketAddr, u64>,
    peer_to_channel: HashMap<SocketAddr, u16>,
    channel_to_peer: HashMap<u16, SocketAddr>,
    next_channel: u16,
    pending: Vec<PendingTx>,
    outbox: VecDeque<Vec<u8>>,
    tx_seq: u64,
}

impl TurnClient {
    pub fn new(
        server: SocketAddr,
        username: String,
        password: String,
        policy: IceSecurityPolicy,
    ) -> Result<Self, &'static str> {
        if !is_target_allowed(server, &policy) {
            return Err("TURN server address blocked by SSRF policy");
        }
        Ok(Self {
            server,
            username,
            password,
            policy,
            realm: None,
            nonce: None,
            key: None,
            state: TurnState::Idle,
            relayed_addr: None,
            refresh_due_ms: None,
            permissions: HashMap::new(),
            peer_to_channel: HashMap::new(),
            channel_to_peer: HashMap::new(),
            next_channel: MIN_CHANNEL,
            pending: Vec::new(),
            outbox: VecDeque::new(),
            tx_seq: 1,
        })
    }

    pub fn server(&self) -> SocketAddr {
        self.server
    }

    pub fn state(&self) -> TurnState {
        self.state
    }

    pub fn relayed_addr(&self) -> Option<SocketAddr> {
        self.relayed_addr
    }

    pub fn channel_for(&self, peer: SocketAddr) -> Option<u16> {
        self.peer_to_channel.get(&peer).copied()
    }

    /// Computes RFC 5389 §15.4 long-term credential key: `MD5(username ":" realm ":" password)`.
    pub fn long_term_key(username: &str, realm: &str, password: &str) -> [u8; 16] {
        let mut buf = Vec::with_capacity(username.len() + realm.len() + password.len() + 2);
        buf.extend_from_slice(username.as_bytes());
        buf.push(b':');
        buf.extend_from_slice(realm.as_bytes());
        buf.push(b':');
        buf.extend_from_slice(password.as_bytes());
        md5_hash(&buf)
    }

    fn next_tx(&mut self) -> [u8; 12] {
        let mut tx = [0u8; 12];
        if os_random(&mut tx).is_err() {
            let n = self.tx_seq;
            self.tx_seq = self.tx_seq.wrapping_add(1);
            tx[..8].copy_from_slice(&n.to_be_bytes());
        }
        tx
    }

    fn sign_if_authed(&self, pkt: &mut Vec<u8>) {
        if let (Some(realm), Some(nonce), Some(key)) = (&self.realm, &self.nonce, &self.key) {
            stun_put_attr(pkt, attr::USERNAME, self.username.as_bytes());
            stun_put_attr(pkt, turn_attr::REALM, realm.as_bytes());
            stun_put_attr(pkt, turn_attr::NONCE, nonce.as_bytes());
            stun_put_integrity(pkt, key);
        }
        stun_put_fingerprint(pkt);
    }

    fn send_allocate(&mut self, authed: bool, now_ms: u64) {
        let tx = self.next_tx();
        let mut pkt = stun_begin(METHOD_ALLOCATE, Class::Request, &tx, 160);
        // REQUESTED-TRANSPORT: UDP (17), 3 reserved zero bytes.
        stun_put_attr(&mut pkt, turn_attr::REQUESTED_TRANSPORT, &[17, 0, 0, 0]);
        stun_put_attr(&mut pkt, turn_attr::LIFETIME, &DEFAULT_LIFETIME_SECS.to_be_bytes());
        if authed {
            self.sign_if_authed(&mut pkt);
        } else {
            stun_put_fingerprint(&mut pkt);
        }
        self.state = TurnState::Allocating;
        self.enqueue_pending(tx, PendingKind::Allocate { authed }, pkt, now_ms);
    }

    /// Starts TURN UDP allocation.
    pub fn allocate(&mut self, now_ms: u64) {
        if self.state == TurnState::Idle {
            self.send_allocate(self.key.is_some(), now_ms);
        }
    }

    /// Installs permission for `peer` (subject to SSRF filtering).
    pub fn create_permission(&mut self, peer: SocketAddr, now_ms: u64) -> bool {
        if self.relayed_addr.is_none() || !is_target_allowed(peer, &self.policy) {
            return false;
        }
        let tx = self.next_tx();
        let mut pkt = stun_begin(METHOD_CREATE_PERMISSION, Class::Request, &tx, 160);
        let xor_peer = stun_encode_xor_addr(&tx, peer);
        stun_put_attr(&mut pkt, turn_attr::XOR_PEER_ADDRESS, &xor_peer);
        self.sign_if_authed(&mut pkt);
        self.enqueue_pending(tx, PendingKind::CreatePermission { peer }, pkt, now_ms);
        true
    }

    /// Binds a 4-byte `ChannelData` channel (`0x4000..=0x7FFF`) for `peer` (subject to SSRF filtering).
    pub fn bind_channel(&mut self, peer: SocketAddr, now_ms: u64) -> Option<u16> {
        if self.relayed_addr.is_none() || !is_target_allowed(peer, &self.policy) {
            return None;
        }
        if let Some(&ch) = self.peer_to_channel.get(&peer) {
            return Some(ch);
        }
        if self.next_channel > MAX_CHANNEL {
            return None;
        }
        let channel = self.next_channel;
        self.next_channel = self.next_channel.saturating_add(1);
        let tx = self.next_tx();
        let mut pkt = stun_begin(METHOD_CHANNEL_BIND, Class::Request, &tx, 160);
        let ch_attr = [(channel >> 8) as u8, channel as u8, 0, 0];
        stun_put_attr(&mut pkt, turn_attr::CHANNEL_NUMBER, &ch_attr);
        let xor_peer = stun_encode_xor_addr(&tx, peer);
        stun_put_attr(&mut pkt, turn_attr::XOR_PEER_ADDRESS, &xor_peer);
        self.sign_if_authed(&mut pkt);
        self.enqueue_pending(tx, PendingKind::ChannelBind { peer, channel }, pkt, now_ms);
        Some(channel)
    }

    /// Sends `Refresh(lifetime=0)` to cleanly release the TURN allocation on shutdown.
    pub fn deallocate(&mut self, now_ms: u64) {
        if self.relayed_addr.is_none() {
            return;
        }
        self.send_refresh(0, now_ms);
        self.relayed_addr = None;
        self.refresh_due_ms = None;
    }

    fn send_refresh(&mut self, lifetime: u32, now_ms: u64) {
        let tx = self.next_tx();
        let mut pkt = stun_begin(METHOD_REFRESH, Class::Request, &tx, 160);
        stun_put_attr(&mut pkt, turn_attr::LIFETIME, &lifetime.to_be_bytes());
        self.sign_if_authed(&mut pkt);
        self.enqueue_pending(tx, PendingKind::Refresh { lifetime }, pkt, now_ms);
    }

    fn enqueue_pending(&mut self, tx: [u8; 12], kind: PendingKind, packet: Vec<u8>, now_ms: u64) {
        if self.pending.len() >= 32 {
            return;
        }
        self.outbox.push_back(packet.clone());
        self.pending.push(PendingTx {
            tx,
            kind,
            packet,
            last_sent_ms: now_ms,
            retries: 1,
        });
    }

    /// Wraps an outgoing peer payload using 4-byte `ChannelData` when bound, or `Send` indication.
    pub fn wrap_send(&mut self, peer: SocketAddr, payload: &[u8]) -> Option<Vec<u8>> {
        if self.relayed_addr.is_none() || !is_target_allowed(peer, &self.policy) {
            return None;
        }
        let len = u16::try_from(payload.len()).ok()?;
        if let Some(&ch) = self.peer_to_channel.get(&peer) {
            let mut out = Vec::with_capacity(4 + payload.len());
            out.extend_from_slice(&ch.to_be_bytes());
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(payload);
            return Some(out);
        }
        if !self.permissions.contains_key(&peer) {
            return None;
        }
        let tx = self.next_tx();
        let mut pkt = stun_begin(METHOD_SEND, Class::Indication, &tx, 48 + payload.len());
        let xor_peer = stun_encode_xor_addr(&tx, peer);
        stun_put_attr(&mut pkt, turn_attr::XOR_PEER_ADDRESS, &xor_peer);
        stun_put_attr(&mut pkt, turn_attr::DATA, payload);
        Some(pkt)
    }

    /// Processes an incoming UDP datagram from the TURN server (STUN control or `ChannelData`).
    /// Never panics on truncated or malformed packets.
    pub fn receive(&mut self, datagram: &[u8], now_ms: u64) -> TurnInput {
        let Some(&first) = datagram.first() else {
            return TurnInput::Ignored;
        };
        // RFC 5766 §11.4: ChannelData starts with channel number 0x4000..=0x7FFF (first byte 0x40..=0x7F).
        if (0x40..=0x7F).contains(&first) {
            if datagram.len() < 4 {
                return TurnInput::Ignored;
            }
            let ch = u16::from_be_bytes([datagram[0], datagram[1]]);
            let len = usize::from(u16::from_be_bytes([datagram[2], datagram[3]]));
            let Some(body) = datagram.get(4..4 + len) else {
                return TurnInput::Ignored;
            };
            let Some(&peer) = self.channel_to_peer.get(&ch) else {
                return TurnInput::Ignored;
            };
            return TurnInput::PeerData {
                peer,
                data: body.to_vec(),
            };
        }

        let Ok(msg) = stun::parse(datagram) else {
            return TurnInput::Ignored;
        };

        // Incoming Data indication (relayed peer packet without bound channel).
        if msg.class == Class::Indication && msg.method == METHOD_DATA {
            let Some(peer_attr) = msg.get(turn_attr::XOR_PEER_ADDRESS) else {
                return TurnInput::Ignored;
            };
            let Some(peer) = stun_decode_xor_addr(&msg.transaction, peer_attr) else {
                return TurnInput::Ignored;
            };
            let Some(data) = msg.get(turn_attr::DATA) else {
                return TurnInput::Ignored;
            };
            return TurnInput::PeerData {
                peer,
                data: data.to_vec(),
            };
        }

        let Some(pos) = self.pending.iter().position(|p| p.tx == msg.transaction) else {
            return TurnInput::Ignored;
        };
        let entry = self.pending.remove(pos);

        if msg.class == Class::Error {
            let code = stun_error_code(&msg).unwrap_or(500);
            if matches!(code, 401 | 438) {
                let realm = msg
                    .get(turn_attr::REALM)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .map(str::to_string);
                let nonce = msg
                    .get(turn_attr::NONCE)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .map(str::to_string);
                if let (Some(r), Some(n)) = (realm, nonce) {
                    self.key = Some(Self::long_term_key(&self.username, &r, &self.password));
                    self.realm = Some(r);
                    self.nonce = Some(n);
                    match entry.kind {
                        PendingKind::Allocate { authed: false } => {
                            self.send_allocate(true, now_ms);
                            return TurnInput::Control;
                        }
                        PendingKind::Allocate { authed: true } if code == 438 => {
                            self.send_allocate(true, now_ms);
                            return TurnInput::Control;
                        }
                        PendingKind::CreatePermission { peer } if code == 438 => {
                            self.create_permission(peer, now_ms);
                            return TurnInput::Control;
                        }
                        PendingKind::Refresh { lifetime } if code == 438 => {
                            self.send_refresh(lifetime, now_ms);
                            return TurnInput::Control;
                        }
                        _ => {}
                    }
                }
            }
            if matches!(entry.kind, PendingKind::Allocate { .. }) {
                self.state = TurnState::Failed;
            }
            return TurnInput::Control;
        }

        if msg.class != Class::Success {
            return TurnInput::Ignored;
        }

        // Verify MESSAGE-INTEGRITY on authenticated responses when key is established.
        if let Some(key) = &self.key {
            if msg.has(attr::MESSAGE_INTEGRITY) && !stun::check_integrity(datagram, key) {
                return TurnInput::Ignored;
            }
        }

        match entry.kind {
            PendingKind::Allocate { .. } => {
                let Some(relayed_raw) = msg.get(turn_attr::XOR_RELAYED_ADDRESS) else {
                    self.state = TurnState::Failed;
                    return TurnInput::Control;
                };
                let Some(relayed) = stun_decode_xor_addr(&msg.transaction, relayed_raw) else {
                    self.state = TurnState::Failed;
                    return TurnInput::Control;
                };
                let lifetime_s = msg
                    .get(turn_attr::LIFETIME)
                    .and_then(|b| <[u8; 4]>::try_from(b).ok())
                    .map(u32::from_be_bytes)
                    .unwrap_or(DEFAULT_LIFETIME_SECS);
                let refresh_ms = (u64::from(lifetime_s) * 1000)
                    .saturating_sub(60_000)
                    .min(REFRESH_LEAD_MS)
                    .max(10_000);
                self.relayed_addr = Some(relayed);
                self.state = TurnState::Allocated(relayed);
                self.refresh_due_ms = Some(now_ms.saturating_add(refresh_ms));
                TurnInput::Allocated(relayed)
            }
            PendingKind::Refresh { lifetime } => {
                if lifetime == 0 {
                    self.relayed_addr = None;
                    self.refresh_due_ms = None;
                } else {
                    self.refresh_due_ms = Some(now_ms.saturating_add(REFRESH_LEAD_MS));
                }
                TurnInput::Control
            }
            PendingKind::CreatePermission { peer } => {
                self.permissions.insert(peer, now_ms.saturating_add(300_000));
                TurnInput::Control
            }
            PendingKind::ChannelBind { peer, channel } => {
                self.permissions.insert(peer, now_ms.saturating_add(300_000));
                self.peer_to_channel.insert(peer, channel);
                self.channel_to_peer.insert(channel, peer);
                TurnInput::ChannelBound { peer, channel }
            }
        }
    }

    /// Drives retransmissions and periodic allocation refresh; returns next outgoing datagram.
    pub fn poll_transmit(&mut self, now_ms: u64) -> Option<Vec<u8>> {
        if let Some(pkt) = self.outbox.pop_front() {
            return Some(pkt);
        }
        if let Some(due) = self.refresh_due_ms {
            if now_ms >= due && self.relayed_addr.is_some() {
                self.refresh_due_ms = Some(now_ms.saturating_add(REFRESH_LEAD_MS));
                self.send_refresh(DEFAULT_LIFETIME_SECS, now_ms);
                return self.outbox.pop_front();
            }
        }
        let mut failed_alloc = false;
        let mut resend = None;
        self.pending.retain_mut(|p| {
            let rto = RETRANSMIT_MS << p.retries.saturating_sub(1).min(3);
            if now_ms.saturating_sub(p.last_sent_ms) >= rto {
                if p.retries >= MAX_RETRIES {
                    if matches!(p.kind, PendingKind::Allocate { .. }) {
                        failed_alloc = true;
                    }
                    return false;
                }
                if resend.is_none() {
                    p.last_sent_ms = now_ms;
                    p.retries = p.retries.saturating_add(1);
                    resend = Some(p.packet.clone());
                }
            }
            true
        });
        if failed_alloc {
            self.state = TurnState::Failed;
        }
        resend
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_udp_allocate_channel_bind_roundtrip() {
        let policy = IceSecurityPolicy {
            allow_loopback_ice: true,
            allow_private_ice: false,
            enforce_lan_guard: false,
        };
        let server: SocketAddr = "127.0.0.1:3478".parse().unwrap();
        let relayed: SocketAddr = "198.51.100.10:49152".parse().unwrap();
        let peer: SocketAddr = "203.0.113.55:51234".parse().unwrap();

        let mut client = TurnClient::new(server, "alice".into(), "s3cr3t".into(), policy).unwrap();
        client.allocate(0);

        // 1. Initial Allocate (unauthenticated) -> mock TURN responds 401 with realm + nonce.
        let req1 = client.poll_transmit(0).expect("initial Allocate");
        let m1 = stun::parse(&req1).unwrap();
        assert_eq!((m1.class, m1.method), (Class::Request, METHOD_ALLOCATE));
        assert!(!m1.has(attr::MESSAGE_INTEGRITY));

        let mut err401 = stun_begin(METHOD_ALLOCATE, Class::Error, &m1.transaction, 128);
        stun_put_attr(&mut err401, attr::ERROR_CODE, &[0, 0, 4, 1, b'U', b'n', b'a', b'u', b't', b'h']);
        stun_put_attr(&mut err401, turn_attr::REALM, b"makepad.test");
        stun_put_attr(&mut err401, turn_attr::NONCE, b"nonce-1234");
        stun_put_fingerprint(&mut err401);
        assert_eq!(client.receive(&err401, 10), TurnInput::Control);

        // 2. Authenticated Allocate retry with MD5(user:realm:pass) MESSAGE-INTEGRITY.
        let req2 = client.poll_transmit(10).expect("authed Allocate");
        let m2 = stun::parse(&req2).unwrap();
        assert_eq!((m2.class, m2.method), (Class::Request, METHOD_ALLOCATE));
        let key = TurnClient::long_term_key("alice", "makepad.test", "s3cr3t");
        assert!(stun::check_integrity(&req2, &key), "TURN Allocate MESSAGE-INTEGRITY must verify");
        assert!(stun::check_fingerprint(&req2));

        let mut alloc_ok = stun_begin(METHOD_ALLOCATE, Class::Success, &m2.transaction, 128);
        let xor_rel = stun_encode_xor_addr(&m2.transaction, relayed);
        stun_put_attr(&mut alloc_ok, turn_attr::XOR_RELAYED_ADDRESS, &xor_rel);
        stun_put_attr(&mut alloc_ok, turn_attr::LIFETIME, &600u32.to_be_bytes());
        stun_put_integrity(&mut alloc_ok, &key);
        stun_put_fingerprint(&mut alloc_ok);
        assert_eq!(client.receive(&alloc_ok, 20), TurnInput::Allocated(relayed));
        assert_eq!(client.state(), TurnState::Allocated(relayed));

        // 3. CreatePermission + ChannelBind.
        assert!(client.create_permission(peer, 30));
        let perm_req = client.poll_transmit(30).unwrap();
        let mp = stun::parse(&perm_req).unwrap();
        assert_eq!((mp.class, mp.method), (Class::Request, METHOD_CREATE_PERMISSION));
        assert!(stun::check_integrity(&perm_req, &key));
        let mut perm_ok = stun_begin(METHOD_CREATE_PERMISSION, Class::Success, &mp.transaction, 64);
        stun_put_integrity(&mut perm_ok, &key);
        stun_put_fingerprint(&mut perm_ok);
        assert_eq!(client.receive(&perm_ok, 40), TurnInput::Control);

        let ch = client.bind_channel(peer, 50).expect("channel allocated");
        assert_eq!(ch, 0x4000);
        let bind_req = client.poll_transmit(50).unwrap();
        let mb = stun::parse(&bind_req).unwrap();
        assert_eq!((mb.class, mb.method), (Class::Request, METHOD_CHANNEL_BIND));
        assert!(stun::check_integrity(&bind_req, &key));
        let mut bind_ok = stun_begin(METHOD_CHANNEL_BIND, Class::Success, &mb.transaction, 64);
        stun_put_integrity(&mut bind_ok, &key);
        stun_put_fingerprint(&mut bind_ok);
        assert_eq!(
            client.receive(&bind_ok, 60),
            TurnInput::ChannelBound { peer, channel: 0x4000 }
        );

        // 4. ChannelData 4-byte framing wrap & unwrap byte-for-byte.
        let payload = b"hello-over-turn-channel-data";
        let wrapped = client.wrap_send(peer, payload).expect("ChannelData wrapped");
        assert_eq!(&wrapped[0..2], &0x4000u16.to_be_bytes());
        assert_eq!(&wrapped[2..4], &(payload.len() as u16).to_be_bytes());
        assert_eq!(&wrapped[4..], payload);
        assert_eq!(
            client.receive(&wrapped, 70),
            TurnInput::PeerData {
                peer,
                data: payload.to_vec()
            }
        );
    }
}
