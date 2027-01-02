//! Pure-Rust WireGuard (`Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s`, `#![forbid(unsafe_code)]`, sans-IO).
//! Implements Type 1 Initiation (TAI64N anti-replay), Type 2 Response (PSK), Type 3 Cookie Reply
//! (XChaCha20-Poly1305), Type 4 Transport Data (2048-bit RFC 6479 sliding replay window, roaming,
//! reverse-path AllowedIPs cryptokey routing), and rekey/keepalive/expiry timers.

use crate::aead_ext::{ChaCha20Poly1305, XChaCha20Poly1305};
use crate::crypto::{constant_time_eq, x25519, x25519_public};
use crate::hash_ext::{blake2s_256, blake2s_256_parts, blake2s_mac16, kdf1, kdf2, kdf3};
use std::collections::VecDeque;

pub const WG_DEFAULT_PORT: u16 = 51820;
pub const WG_MTU: usize = 1420;
pub const REKEY_AFTER_MESSAGES: u64 = 1 << 60;
pub const REJECT_AFTER_MESSAGES: u64 = u64::MAX - (1 << 13);
pub const REKEY_AFTER_TIME_MS: u64 = 120_000;
pub const REJECT_AFTER_TIME_MS: u64 = 180_000;
pub const REKEY_TIMEOUT_MS: u64 = 5_000;
pub const KEEPALIVE_TIMEOUT_MS: u64 = 10_000;
const COOKIE_LIFETIME_MS: u64 = 120_000;
const PENDING_QUEUE_CAP: usize = 32;

const CONSTRUCTION: &[u8] = b"Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s";
const IDENTIFIER: &[u8] = b"WireGuard v1 zx2c4 Jason@zx2c4.com";
const LABEL_MAC1: &[u8] = b"mac1----";
const LABEL_COOKIE: &[u8] = b"cookie--";

const MSG_INITIATION: u8 = 1;
const MSG_RESPONSE: u8 = 2;
const MSG_COOKIE_REPLY: u8 = 3;
const MSG_TRANSPORT: u8 = 4;

const INIT_LEN: usize = 148;
const RESP_LEN: usize = 92;
const COOKIE_LEN: usize = 64;
const TRANSPORT_HDR_LEN: usize = 16;

/// Best-effort zeroization under `#![forbid(unsafe_code)]`: `black_box` counts as a reader of the
/// cleared bytes, so the store is not dropped as dead (as `ml_kem768::Secret`).
fn wipe_bytes(buf: &mut [u8]) {
    buf.fill(0);
    std::hint::black_box(buf);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CidrV4 {
    pub network: [u8; 4],
    pub prefix_len: u8,
}

impl CidrV4 {
    pub fn matches(&self, ip: [u8; 4]) -> bool {
        if self.prefix_len == 0 {
            return true;
        }
        let bits = self.prefix_len.min(32);
        let mask = u32::MAX << (32 - bits);
        (u32::from_be_bytes(ip) & mask) == (u32::from_be_bytes(self.network) & mask)
    }
}

#[derive(Clone, Debug)]
pub struct WgPeerConfig {
    pub public_key: [u8; 32],
    pub preshared_key: [u8; 32],
    pub endpoint: Option<([u8; 4], u16)>,
    pub allowed_ips: Vec<CidrV4>,
    pub persistent_keepalive_secs: u16,
}

#[derive(Clone, Debug)]
pub struct WgConfig {
    pub private_key: [u8; 32],
    pub listen_port: u16,
    pub tunnel_ip: [u8; 4],
    pub peers: Vec<WgPeerConfig>,
}

/// 2048-bit sliding anti-replay window (RFC 6479).
#[derive(Clone, Debug)]
pub struct WgReplayWindow {
    highest: u64,
    bitmap: [u64; 32],
    initialized: bool,
}

impl WgReplayWindow {
    pub fn new() -> Self {
        Self { highest: 0, bitmap: [0; 32], initialized: false }
    }

    pub fn check_and_record(&mut self, counter: u64) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.highest = counter;
            self.bitmap = [0; 32];
            self.bitmap[0] = 1;
            return true;
        }
        if counter > self.highest {
            let diff = counter - self.highest;
            if diff >= 2048 {
                self.bitmap = [0; 32];
            } else {
                self.shift_left(diff as usize);
            }
            self.highest = counter;
            self.bitmap[0] |= 1;
            true
        } else {
            let diff = (self.highest - counter) as usize;
            if diff >= 2048 {
                return false;
            }
            let word = diff / 64;
            let bit = 1u64 << (diff % 64);
            if (self.bitmap[word] & bit) != 0 {
                return false;
            }
            self.bitmap[word] |= bit;
            true
        }
    }

    fn shift_left(&mut self, bits: usize) {
        let word_shift = bits / 64;
        let bit_shift = bits % 64;
        let mut next = [0u64; 32];
        for i in word_shift..32 {
            let src = i - word_shift;
            next[i] = self.bitmap[src] << bit_shift;
            if bit_shift != 0 && src > 0 {
                next[i] |= self.bitmap[src - 1] >> (64 - bit_shift);
            }
        }
        self.bitmap = next;
    }
}

impl Default for WgReplayWindow {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WgAction {
    SendUdp { dst_ip: [u8; 4], dst_port: u16, payload: Vec<u8> },
    DeliverInnerIp(Vec<u8>),
}

/// Where a call on the device puts its actions, and where their payloads are written.
pub struct WgOutput<'a> {
    pub actions: &'a mut Vec<WgAction>,
    /// Gives an empty buffer for one payload.
    pub buffer: &'a mut dyn FnMut() -> Vec<u8>,
}

impl WgOutput<'_> {
    /// The actions of one call, in storage of their own.
    fn collect(call: impl FnOnce(&mut WgOutput<'_>)) -> Vec<WgAction> {
        let mut actions = Vec::new();
        call(&mut WgOutput { actions: &mut actions, buffer: &mut Vec::new });
        actions
    }
}

#[derive(Clone)]
struct Session {
    local_index: u32,
    remote_index: u32,
    send_key: [u8; 32],
    recv_key: [u8; 32],
    send_counter: u64,
    replay: WgReplayWindow,
    created_ms: u64,
    last_tx_ms: u64,
    last_rx_ms: u64,
    is_initiator: bool,
    confirmed: bool,
}

impl Session {
    fn zeroize(&mut self) {
        wipe_bytes(&mut self.send_key);
        wipe_bytes(&mut self.recv_key);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.zeroize();
    }
}

struct PendingHandshake {
    local_index: u32,
    eph_priv: [u8; 32],
    ck: [u8; 32],
    h: [u8; 32],
    started_ms: u64,
    last_sent_mac1: [u8; 16],
}

impl Drop for PendingHandshake {
    fn drop(&mut self) {
        wipe_bytes(&mut self.eph_priv);
        wipe_bytes(&mut self.ck);
        wipe_bytes(&mut self.h);
    }
}

struct PeerState {
    cfg: WgPeerConfig,
    mac1_key: [u8; 32],
    cookie_key: [u8; 32],
    static_dh: [u8; 32],
    greatest_timestamp: [u8; 12],
    cookie: Option<([u8; 16], u64)>, // (cookie, expires_ms)
    pending: Option<PendingHandshake>,
    current: Option<Session>,
    previous: Option<Session>,
    next: Option<Session>,
    tx_queue: VecDeque<Vec<u8>>,
    last_handshake_attempt_ms: u64,
}

pub struct WireGuardDevice {
    private_key: [u8; 32],
    public_key: [u8; 32],
    local_mac1_key: [u8; 32],
    local_cookie_key: [u8; 32],
    cookie_secret: [u8; 32],
    cookie_secret_at_ms: u64,
    pub listen_port: u16,
    pub tunnel_ip: [u8; 4],
    pub under_load: bool,
    next_index: u32,
    peers: Vec<PeerState>,
    /// The packet being opened. It is swapped for an empty buffer when it is delivered.
    opened: Vec<u8>,
}

impl Drop for WireGuardDevice {
    fn drop(&mut self) {
        wipe_bytes(&mut self.private_key);
        wipe_bytes(&mut self.cookie_secret);
    }
}

fn initial_ck_h() -> ([u8; 32], [u8; 32]) {
    let ck = blake2s_256(CONSTRUCTION);
    let h = blake2s_256_parts(&[&ck, IDENTIFIER]);
    (ck, h)
}

fn tai64n_from_utc_ns(utc_ns: u64) -> [u8; 12] {
    let secs = (utc_ns / 1_000_000_000).wrapping_add(0x4000_0000_0000_0000).wrapping_add(37);
    let nanos = (utc_ns % 1_000_000_000) as u32;
    let mut out = [0u8; 12];
    out[..8].copy_from_slice(&secs.to_be_bytes());
    out[8..12].copy_from_slice(&nanos.to_be_bytes());
    out
}

fn counter_nonce(counter: u64) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[4..12].copy_from_slice(&counter.to_le_bytes());
    n
}

impl WireGuardDevice {
    pub fn new(cfg: WgConfig) -> Self {
        let public_key = x25519_public(&cfg.private_key);
        let local_mac1_key = blake2s_256_parts(&[LABEL_MAC1, &public_key]);
        let local_cookie_key = blake2s_256_parts(&[LABEL_COOKIE, &public_key]);
        let cookie_secret = blake2s_256_parts(&[b"wg-cookie-init", &public_key]);
        let peers = cfg
            .peers
            .into_iter()
            .map(|p| {
                let mac1_key = blake2s_256_parts(&[LABEL_MAC1, &p.public_key]);
                let cookie_key = blake2s_256_parts(&[LABEL_COOKIE, &p.public_key]);
                let static_dh = x25519(&cfg.private_key, &p.public_key);
                PeerState {
                    cfg: p,
                    mac1_key,
                    cookie_key,
                    static_dh,
                    greatest_timestamp: [0; 12],
                    cookie: None,
                    pending: None,
                    current: None,
                    previous: None,
                    next: None,
                    tx_queue: VecDeque::new(),
                    last_handshake_attempt_ms: 0,
                }
            })
            .collect();
        Self {
            private_key: cfg.private_key,
            public_key,
            local_mac1_key,
            local_cookie_key,
            cookie_secret,
            cookie_secret_at_ms: 0,
            listen_port: cfg.listen_port,
            tunnel_ip: cfg.tunnel_ip,
            under_load: false,
            next_index: 1,
            peers,
            opened: Vec::new(),
        }
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.public_key
    }

    /// Longest-prefix match over all peers' `allowed_ips`.
    fn route_peer_index(&self, ip: [u8; 4]) -> Option<usize> {
        let mut best: Option<(usize, u8)> = None;
        for (idx, peer) in self.peers.iter().enumerate() {
            for cidr in &peer.cfg.allowed_ips {
                if cidr.matches(ip) && best.is_none_or(|(_, p)| cidr.prefix_len >= p) {
                    best = Some((idx, cidr.prefix_len));
                }
            }
        }
        best.map(|(i, _)| i)
    }

    pub fn matches_route(&self, dst_ip: [u8; 4]) -> bool {
        self.route_peer_index(dst_ip).is_some()
    }

    fn alloc_index(&mut self, rand: &[u8; 64]) -> u32 {
        let r = u32::from_le_bytes(rand[32..36].try_into().unwrap());
        let idx = self.next_index ^ r;
        self.next_index = self.next_index.wrapping_add(1).max(1);
        if idx == 0 { 1 } else { idx }
    }

    fn compute_local_cookie(&mut self, src_ip: [u8; 4], src_port: u16, now_ms: u64, rand: &[u8; 64]) -> [u8; 16] {
        if now_ms.saturating_sub(self.cookie_secret_at_ms) >= COOKIE_LIFETIME_MS {
            self.cookie_secret = blake2s_256_parts(&[&self.cookie_secret, &rand[32..64]]);
            self.cookie_secret_at_ms = now_ms;
        }
        blake2s_mac16(&self.cookie_secret, &[&src_ip, &src_port.to_be_bytes()])
    }

    /// Encapsulates an outbound inner IPv4 packet. Queues packet (cap 32) and emits Type 1
    /// initiation if no active session exists; otherwise emits Type 4 encrypted datagram.
    pub fn encapsulate(&mut self, inner_ipv4: &[u8], now_ms: u64, utc_ns: u64, rand: &[u8; 64]) -> Vec<WgAction> {
        WgOutput::collect(|out| self.encapsulate_into(inner_ipv4, now_ms, utc_ns, rand, out))
    }

    /// `encapsulate` in the caller's storage: a packet of a session under way allocates nothing.
    pub fn encapsulate_into(&mut self, inner_ipv4: &[u8], now_ms: u64, utc_ns: u64, rand: &[u8; 64], out: &mut WgOutput<'_>) {
        if inner_ipv4.len() < 20 || (inner_ipv4[0] >> 4) != 4 {
            return;
        }
        let dst_ip: [u8; 4] = inner_ipv4[16..20].try_into().unwrap();
        let Some(pidx) = self.route_peer_index(dst_ip) else { return };
        let needs_handshake = match &self.peers[pidx].current {
            Some(s) => now_ms.saturating_sub(s.created_ms) >= REJECT_AFTER_TIME_MS || s.send_counter >= REJECT_AFTER_MESSAGES,
            None => true,
        };
        if needs_handshake {
            let q = &mut self.peers[pidx].tx_queue;
            if q.len() >= PENDING_QUEUE_CAP {
                q.pop_front();
            }
            q.push_back(inner_ipv4.to_vec());
            let can_init = self.peers[pidx].pending.is_none()
                || now_ms.saturating_sub(self.peers[pidx].last_handshake_attempt_ms) >= REKEY_TIMEOUT_MS;
            if can_init {
                if let Some(act) = self.build_initiation(pidx, now_ms, utc_ns, rand, out.buffer) {
                    out.actions.push(act);
                }
            }
            return;
        }
        if let Some(act) = self.encrypt_transport(pidx, inner_ipv4, now_ms, out.buffer) {
            out.actions.push(act);
        }
        // Proactive rekey trigger when approaching 120s or 2^60 messages.
        let trigger_rekey = self.peers[pidx].current.as_ref().is_some_and(|s| {
            s.is_initiator
                && (now_ms.saturating_sub(s.created_ms) >= REKEY_AFTER_TIME_MS || s.send_counter >= REKEY_AFTER_MESSAGES)
        });
        if trigger_rekey && self.peers[pidx].pending.is_none() {
            if let Some(act) = self.build_initiation(pidx, now_ms, utc_ns, rand, out.buffer) {
                out.actions.push(act);
            }
        }
    }

    fn build_initiation(&mut self, pidx: usize, now_ms: u64, utc_ns: u64, rand: &[u8; 64], buffer: &mut dyn FnMut() -> Vec<u8>) -> Option<WgAction> {
        let (dst_ip, dst_port) = self.peers[pidx].cfg.endpoint?;
        let sender_index = self.alloc_index(rand);
        let peer_pub = self.peers[pidx].cfg.public_key;
        let peer_mac1_key = self.peers[pidx].mac1_key;
        let static_dh = self.peers[pidx].static_dh;
        let cookie = self.peers[pidx].cookie.filter(|&(_, exp)| now_ms < exp).map(|(c, _)| c);

        let (mut ck, mut h) = initial_ck_h();
        h = blake2s_256_parts(&[&h, &peer_pub]);
        let eph_priv: [u8; 32] = rand[..32].try_into().unwrap();
        let eph_pub = x25519_public(&eph_priv);
        ck = kdf1(&ck, &eph_pub);
        h = blake2s_256_parts(&[&h, &eph_pub]);
        let (ck2, mut k) = kdf2(&ck, &x25519(&eph_priv, &peer_pub));
        ck = ck2;
        let enc_static = ChaCha20Poly1305::seal(&k, &[0; 12], &h, &self.public_key);
        h = blake2s_256_parts(&[&h, &enc_static]);
        let (ck3, k2) = kdf2(&ck, &static_dh);
        ck = ck3;
        k = k2;
        let ts = tai64n_from_utc_ns(utc_ns);
        let enc_ts = ChaCha20Poly1305::seal(&k, &[0; 12], &h, &ts);
        h = blake2s_256_parts(&[&h, &enc_ts]);
        wipe_bytes(&mut k);

        let mut msg = buffer();
        msg.clear();
        msg.reserve(INIT_LEN);
        msg.extend_from_slice(&[MSG_INITIATION, 0, 0, 0]);
        msg.extend_from_slice(&sender_index.to_le_bytes());
        msg.extend_from_slice(&eph_pub);
        msg.extend_from_slice(&enc_static);
        msg.extend_from_slice(&enc_ts);
        let mac1 = blake2s_mac16(&peer_mac1_key, &[&msg]);
        msg.extend_from_slice(&mac1);
        let mac2 = match cookie {
            Some(c) => blake2s_mac16(&c, &[&msg]),
            None => [0u8; 16],
        };
        msg.extend_from_slice(&mac2);
        debug_assert_eq!(msg.len(), INIT_LEN);

        self.peers[pidx].pending = Some(PendingHandshake {
            local_index: sender_index,
            eph_priv,
            ck,
            h,
            started_ms: now_ms,
            last_sent_mac1: mac1,
        });
        self.peers[pidx].last_handshake_attempt_ms = now_ms;
        Some(WgAction::SendUdp { dst_ip, dst_port, payload: msg })
    }

    fn encrypt_transport(&mut self, pidx: usize, inner: &[u8], now_ms: u64, buffer: &mut dyn FnMut() -> Vec<u8>) -> Option<WgAction> {
        let (dst_ip, dst_port) = self.peers[pidx].cfg.endpoint?;
        let sess = self.peers[pidx].current.as_mut()?;
        if sess.send_counter >= REJECT_AFTER_MESSAGES || now_ms.saturating_sub(sess.created_ms) >= REJECT_AFTER_TIME_MS {
            return None;
        }
        let counter = sess.send_counter;
        sess.send_counter += 1;
        sess.last_tx_ms = now_ms;
        let padded_len = if inner.is_empty() { 0 } else { (inner.len() + 15) & !15 };
        let tag_at = TRANSPORT_HDR_LEN + padded_len;
        let mut pkt = buffer();
        pkt.clear();
        pkt.reserve(tag_at + 16);
        pkt.extend_from_slice(&[MSG_TRANSPORT, 0, 0, 0]);
        pkt.extend_from_slice(&sess.remote_index.to_le_bytes());
        pkt.extend_from_slice(&counter.to_le_bytes());
        pkt.extend_from_slice(inner);
        pkt.resize(tag_at, 0);
        let aead = ChaCha20Poly1305::new(&sess.send_key);
        let tag = aead.seal_in_place(&counter_nonce(counter), &[], &mut pkt[TRANSPORT_HDR_LEN..]);
        pkt.extend_from_slice(&tag);
        Some(WgAction::SendUdp { dst_ip, dst_port, payload: pkt })
    }

    /// Processes an inbound outer UDP packet on `listen_port`.
    pub fn on_udp(
        &mut self,
        src_ip: [u8; 4],
        src_port: u16,
        pkt: &[u8],
        now_ms: u64,
        utc_ns: u64,
        rand: &[u8; 64],
    ) -> Vec<WgAction> {
        WgOutput::collect(|out| self.on_udp_into((src_ip, src_port), pkt, now_ms, utc_ns, rand, out))
    }

    /// `on_udp` in the caller's storage: a packet of a session under way allocates nothing.
    pub fn on_udp_into(
        &mut self,
        (src_ip, src_port): ([u8; 4], u16),
        pkt: &[u8],
        now_ms: u64,
        _utc_ns: u64,
        rand: &[u8; 64],
        out: &mut WgOutput<'_>,
    ) {
        let Some(&kind) = pkt.first() else { return };
        if pkt.len() < 4 || pkt[1..4] != [0, 0, 0] {
            return;
        }
        match kind {
            MSG_INITIATION if pkt.len() == INIT_LEN => self.on_initiation(src_ip, src_port, pkt, now_ms, rand, out),
            MSG_RESPONSE if pkt.len() == RESP_LEN => self.on_response(src_ip, src_port, pkt, now_ms, out),
            MSG_COOKIE_REPLY if pkt.len() == COOKIE_LEN => self.on_cookie_reply(pkt, now_ms),
            MSG_TRANSPORT if pkt.len() >= TRANSPORT_HDR_LEN + 16 => self.on_transport(src_ip, src_port, pkt, now_ms, out),
            _ => {}
        }
    }

    fn on_initiation(&mut self, src_ip: [u8; 4], src_port: u16, pkt: &[u8], now_ms: u64, rand: &[u8; 64], out: &mut WgOutput<'_>) {
        let expected_mac1 = blake2s_mac16(&self.local_mac1_key, &[&pkt[..116]]);
        if !constant_time_eq(&expected_mac1, &pkt[116..132]) {
            return;
        }
        let sender_index = u32::from_le_bytes(pkt[4..8].try_into().unwrap());
        if self.under_load {
            let cookie = self.compute_local_cookie(src_ip, src_port, now_ms, rand);
            let expected_mac2 = blake2s_mac16(&cookie, &[&pkt[..132]]);
            if !constant_time_eq(&expected_mac2, &pkt[132..148]) {
                // Emit Type 3 Cookie Reply (64 bytes).
                let nonce24: [u8; 24] = rand[40..64].try_into().unwrap();
                let enc_cookie = XChaCha20Poly1305::seal(&self.local_cookie_key, &nonce24, &pkt[116..132], &cookie);
                let mut reply = (out.buffer)();
                reply.clear();
                reply.reserve(COOKIE_LEN);
                reply.extend_from_slice(&[MSG_COOKIE_REPLY, 0, 0, 0]);
                reply.extend_from_slice(&sender_index.to_le_bytes());
                reply.extend_from_slice(&nonce24);
                reply.extend_from_slice(&enc_cookie);
                debug_assert_eq!(reply.len(), COOKIE_LEN);
                out.actions.push(WgAction::SendUdp { dst_ip: src_ip, dst_port: src_port, payload: reply });
                return;
            }
        }

        let ie_pub: [u8; 32] = pkt[8..40].try_into().unwrap();
        let enc_static = &pkt[40..88];
        let enc_ts = &pkt[88..116];

        let (mut ck, mut h) = initial_ck_h();
        h = blake2s_256_parts(&[&h, &self.public_key]);
        ck = kdf1(&ck, &ie_pub);
        h = blake2s_256_parts(&[&h, &ie_pub]);
        let (ck2, mut k) = kdf2(&ck, &x25519(&self.private_key, &ie_pub));
        ck = ck2;
        let Some(peer_static) = ChaCha20Poly1305::open(&k, &[0; 12], &h, enc_static) else {
            wipe_bytes(&mut k);
            return;
        };
        h = blake2s_256_parts(&[&h, enc_static]);
        let Some(pidx) = self.peers.iter().position(|p| p.cfg.public_key.as_slice() == peer_static.as_slice()) else {
            wipe_bytes(&mut k);
            return;
        };
        let (ck3, k2) = kdf2(&ck, &self.peers[pidx].static_dh);
        ck = ck3;
        k = k2;
        let Some(ts) = ChaCha20Poly1305::open(&k, &[0; 12], &h, enc_ts) else {
            wipe_bytes(&mut k);
            return;
        };
        wipe_bytes(&mut k);
        let ts_arr: [u8; 12] = ts.as_slice().try_into().unwrap();
        // Strictly reject replayed or stale TAI64N handshake timestamps.
        if ts_arr <= self.peers[pidx].greatest_timestamp {
            return;
        }
        self.peers[pidx].greatest_timestamp = ts_arr;
        self.peers[pidx].cfg.endpoint = Some((src_ip, src_port));
        h = blake2s_256_parts(&[&h, enc_ts]);

        // Build Type 2 Response (92 bytes).
        let local_index = self.alloc_index(rand);
        let mut re_priv: [u8; 32] = rand[..32].try_into().unwrap();
        let re_pub = x25519_public(&re_priv);
        ck = kdf1(&ck, &re_pub);
        h = blake2s_256_parts(&[&h, &re_pub]);
        ck = kdf1(&ck, &x25519(&re_priv, &ie_pub));
        ck = kdf1(&ck, &x25519(&re_priv, &self.peers[pidx].cfg.public_key));
        let (ck_fin, mut tau, mut k_empty) = kdf3(&ck, &self.peers[pidx].cfg.preshared_key);
        ck = ck_fin;
        h = blake2s_256_parts(&[&h, &tau]);
        let enc_nothing = ChaCha20Poly1305::seal(&k_empty, &[0; 12], &h, &[]);
        let (t_recv, t_send) = kdf2(&ck, &[]);
        wipe_bytes(&mut re_priv);
        wipe_bytes(&mut ck);
        wipe_bytes(&mut tau);
        wipe_bytes(&mut k_empty);

        let mut resp = (out.buffer)();
        resp.clear();
        resp.reserve(RESP_LEN);
        resp.extend_from_slice(&[MSG_RESPONSE, 0, 0, 0]);
        resp.extend_from_slice(&local_index.to_le_bytes());
        resp.extend_from_slice(&sender_index.to_le_bytes());
        resp.extend_from_slice(&re_pub);
        resp.extend_from_slice(&enc_nothing);
        let mac1 = blake2s_mac16(&self.peers[pidx].mac1_key, &[&resp]);
        resp.extend_from_slice(&mac1);
        let mac2 = match self.peers[pidx].cookie.filter(|&(_, exp)| now_ms < exp) {
            Some((c, _)) => blake2s_mac16(&c, &[&resp]),
            None => [0u8; 16],
        };
        resp.extend_from_slice(&mac2);
        debug_assert_eq!(resp.len(), RESP_LEN);

        self.peers[pidx].next = Some(Session {
            local_index,
            remote_index: sender_index,
            send_key: t_send,
            recv_key: t_recv,
            send_counter: 0,
            replay: WgReplayWindow::new(),
            created_ms: now_ms,
            last_tx_ms: now_ms,
            last_rx_ms: now_ms,
            is_initiator: false,
            confirmed: false,
        });
        out.actions.push(WgAction::SendUdp { dst_ip: src_ip, dst_port: src_port, payload: resp });
    }

    fn on_response(&mut self, src_ip: [u8; 4], src_port: u16, pkt: &[u8], now_ms: u64, out: &mut WgOutput<'_>) {
        let expected_mac1 = blake2s_mac16(&self.local_mac1_key, &[&pkt[..60]]);
        if !constant_time_eq(&expected_mac1, &pkt[60..76]) {
            return;
        }
        let sender_index = u32::from_le_bytes(pkt[4..8].try_into().unwrap());
        let receiver_index = u32::from_le_bytes(pkt[8..12].try_into().unwrap());
        let Some(pidx) = self.peers.iter().position(|p| p.pending.as_ref().is_some_and(|h| h.local_index == receiver_index)) else {
            return;
        };
        let re_pub: [u8; 32] = pkt[12..44].try_into().unwrap();
        let enc_nothing = &pkt[44..60];

        let (eph_priv, mut ck, mut h) = {
            let ph = self.peers[pidx].pending.as_ref().unwrap();
            (ph.eph_priv, ph.ck, ph.h)
        };
        ck = kdf1(&ck, &re_pub);
        h = blake2s_256_parts(&[&h, &re_pub]);
        ck = kdf1(&ck, &x25519(&eph_priv, &re_pub));
        ck = kdf1(&ck, &x25519(&self.private_key, &re_pub));
        let (ck_fin, mut tau, mut k_empty) = kdf3(&ck, &self.peers[pidx].cfg.preshared_key);
        ck = ck_fin;
        h = blake2s_256_parts(&[&h, &tau]);
        let opened = ChaCha20Poly1305::open(&k_empty, &[0; 12], &h, enc_nothing);
        wipe_bytes(&mut tau);
        wipe_bytes(&mut k_empty);
        if opened.as_deref() != Some(&[][..]) {
            wipe_bytes(&mut ck);
            return;
        }
        let (t_send, t_recv) = kdf2(&ck, &[]);
        wipe_bytes(&mut ck);

        self.peers[pidx].pending = None;
        self.peers[pidx].cfg.endpoint = Some((src_ip, src_port));
        let old = self.peers[pidx].current.take();
        self.peers[pidx].previous = old;
        self.peers[pidx].current = Some(Session {
            local_index: receiver_index,
            remote_index: sender_index,
            send_key: t_send,
            recv_key: t_recv,
            send_counter: 0,
            replay: WgReplayWindow::new(),
            created_ms: now_ms,
            last_tx_ms: now_ms,
            last_rx_ms: now_ms,
            is_initiator: true,
            confirmed: true,
        });

        if self.peers[pidx].tx_queue.is_empty() {
            // Send empty keepalive so responder promotes `next` -> `current`.
            if let Some(act) = self.encrypt_transport(pidx, &[], now_ms, out.buffer) {
                out.actions.push(act);
            }
        } else {
            while let Some(pkt_in) = self.peers[pidx].tx_queue.pop_front() {
                if let Some(act) = self.encrypt_transport(pidx, &pkt_in, now_ms, out.buffer) {
                    out.actions.push(act);
                }
            }
        }
    }

    fn on_cookie_reply(&mut self, pkt: &[u8], now_ms: u64) {
        let receiver_index = u32::from_le_bytes(pkt[4..8].try_into().unwrap());
        let nonce24: [u8; 24] = pkt[8..32].try_into().unwrap();
        let enc_cookie = &pkt[32..64];
        for peer in &mut self.peers {
            if let Some(ph) = &peer.pending {
                if ph.local_index == receiver_index {
                    if let Some(cookie) = XChaCha20Poly1305::open(&peer.cookie_key, &nonce24, &ph.last_sent_mac1, enc_cookie) {
                        if let Ok(c16) = <[u8; 16]>::try_from(cookie.as_slice()) {
                            peer.cookie = Some((c16, now_ms.saturating_add(COOKIE_LIFETIME_MS)));
                            // Allow immediate re-initiation with valid mac2 on next poll/encapsulate.
                            peer.last_handshake_attempt_ms = 0;
                        }
                    }
                    break;
                }
            }
        }
    }

    fn on_transport(&mut self, src_ip: [u8; 4], src_port: u16, pkt: &[u8], now_ms: u64, out: &mut WgOutput<'_>) {
        let receiver_index = u32::from_le_bytes(pkt[4..8].try_into().unwrap());
        let counter = u64::from_le_bytes(pkt[8..16].try_into().unwrap());
        if counter >= REJECT_AFTER_MESSAGES {
            return;
        }
        let ct = &pkt[TRANSPORT_HDR_LEN..];
        let mut matched = None;
        let opened = &mut self.opened;
        for (pidx, peer) in self.peers.iter_mut().enumerate() {
            // Check current, next (promoting on auth!), and previous.
            let mut promote_next = false;
            let mut try_slot = |slot: &mut Option<Session>| {
                let Some(s) = slot.as_mut() else { return false };
                if s.local_index != receiver_index || now_ms.saturating_sub(s.created_ms) >= REJECT_AFTER_TIME_MS {
                    return false;
                }
                opened.clear();
                if !ChaCha20Poly1305::new(&s.recv_key).open_into(&counter_nonce(counter), &[], ct, opened) || !s.replay.check_and_record(counter) {
                    return false;
                }
                s.last_rx_ms = now_ms;
                s.confirmed = true;
                true
            };
            let ours = if try_slot(&mut peer.current) {
                true
            } else if try_slot(&mut peer.next) {
                promote_next = true;
                true
            } else {
                try_slot(&mut peer.previous)
            };
            if ours {
                if promote_next {
                    peer.previous = peer.current.take();
                    peer.current = peer.next.take();
                }
                peer.cfg.endpoint = Some((src_ip, src_port)); // roaming
                matched = Some(pidx);
                break;
            }
        }
        let Some(pidx) = matched else { return };
        let pt = &self.opened;
        if pt.is_empty() {
            return; // keepalive
        }
        if pt.len() < 20 || (pt[0] >> 4) != 4 {
            return;
        }
        let total_len = usize::from(u16::from_be_bytes([pt[2], pt[3]]));
        if total_len < 20 || total_len > pt.len() {
            return;
        }
        // Reverse-path cryptokey routing check: inner src_ip must match THIS peer's AllowedIPs!
        let inner_src: [u8; 4] = pt[12..16].try_into().unwrap();
        if self.route_peer_index(inner_src) != Some(pidx) {
            return;
        }
        let mut packet = std::mem::replace(&mut self.opened, (out.buffer)());
        packet.truncate(total_len);
        out.actions.push(WgAction::DeliverInnerIp(packet));
    }

    /// Drives rekey, handshake retry (5 s), persistent keepalive, and session expiry (180 s).
    pub fn poll_timers(&mut self, now_ms: u64, utc_ns: u64, rand: &[u8; 64]) -> Vec<WgAction> {
        WgOutput::collect(|out| self.poll_timers_into(now_ms, utc_ns, rand, out))
    }

    /// `poll_timers` in the caller's storage.
    pub fn poll_timers_into(&mut self, now_ms: u64, utc_ns: u64, rand: &[u8; 64], out: &mut WgOutput<'_>) {
        for pidx in 0..self.peers.len() {
            // 1. Expire sessions >= REJECT_AFTER_TIME_MS (180 s).
            {
                let peer = &mut self.peers[pidx];
                for slot in [&mut peer.current, &mut peer.previous, &mut peer.next] {
                    if slot.as_ref().is_some_and(|s| now_ms.saturating_sub(s.created_ms) >= REJECT_AFTER_TIME_MS) {
                        *slot = None;
                    }
                }
            }
            // 2. Retry pending handshake after REKEY_TIMEOUT_MS (5 s), or immediately if cookie arrived.
            let retry_hs = self.peers[pidx].pending.as_ref().is_some_and(|ph| {
                self.peers[pidx].last_handshake_attempt_ms == 0
                    || now_ms.saturating_sub(ph.started_ms) >= REKEY_TIMEOUT_MS
            });
            if retry_hs {
                if let Some(act) = self.build_initiation(pidx, now_ms, utc_ns, rand, out.buffer) {
                    out.actions.push(act);
                }
                continue;
            }
            // 3. Proactive rekey at REKEY_AFTER_TIME_MS (120 s).
            let need_rekey = self.peers[pidx].current.as_ref().is_some_and(|s| {
                s.is_initiator && now_ms.saturating_sub(s.created_ms) >= REKEY_AFTER_TIME_MS
            });
            if need_rekey && self.peers[pidx].pending.is_none() {
                if let Some(act) = self.build_initiation(pidx, now_ms, utc_ns, rand, out.buffer) {
                    out.actions.push(act);
                }
                continue;
            }
            // 4. Persistent keepalive.
            let ka_secs = self.peers[pidx].cfg.persistent_keepalive_secs;
            if ka_secs > 0 {
                let ka_ms = u64::from(ka_secs) * 1000;
                let send_ka = self.peers[pidx].current.as_ref().is_some_and(|s| {
                    now_ms.saturating_sub(s.last_tx_ms) >= ka_ms && now_ms.saturating_sub(s.last_rx_ms) >= ka_ms
                });
                if send_ka {
                    if let Some(act) = self.encrypt_transport(pidx, &[], now_ms, out.buffer) {
                        out.actions.push(act);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_ipv4(src: [u8; 4], dst: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let total = (20 + payload.len()) as u16;
        let mut p = vec![
            0x45, 0, (total >> 8) as u8, total as u8, 0, 1, 0x40, 0, 64, 17, 0, 0,
            src[0], src[1], src[2], src[3], dst[0], dst[1], dst[2], dst[3],
        ];
        p.extend_from_slice(payload);
        p
    }

    #[test]
    fn wireguard_noise_ikpsk2_handshake_transport_and_replay() {
        let alice_priv = [0x11u8; 32];
        let bob_priv = [0x22u8; 32];
        let psk = [0xAAu8; 32];
        let alice_pub = x25519_public(&alice_priv);
        let bob_pub = x25519_public(&bob_priv);

        let mut alice = WireGuardDevice::new(WgConfig {
            private_key: alice_priv,
            listen_port: 51820,
            tunnel_ip: [10, 99, 0, 2],
            peers: vec![WgPeerConfig {
                public_key: bob_pub,
                preshared_key: psk,
                endpoint: Some(([203, 0, 113, 2], 51820)),
                allowed_ips: vec![CidrV4 { network: [10, 99, 0, 1], prefix_len: 32 }],
                persistent_keepalive_secs: 25,
            }],
        });
        let mut bob = WireGuardDevice::new(WgConfig {
            private_key: bob_priv,
            listen_port: 51820,
            tunnel_ip: [10, 99, 0, 1],
            peers: vec![WgPeerConfig {
                public_key: alice_pub,
                preshared_key: psk,
                endpoint: None, // learned on handshake
                allowed_ips: vec![CidrV4 { network: [10, 99, 0, 2], prefix_len: 32 }],
                persistent_keepalive_secs: 0,
            }],
        });

        let rand_a = [0x33u8; 64];
        let rand_b = [0x44u8; 64];
        let utc_t1 = 1_796_601_600_000_000_000u64;

        // 1. Cookie challenge under load: Bob under_load -> Type 3 Cookie Reply -> Alice retries with valid MAC2!
        bob.under_load = true;
        let pkt1 = fake_ipv4([10, 99, 0, 2], [10, 99, 0, 1], b"hello-wg-1");
        let init_acts = alice.encapsulate(&pkt1, 1000, utc_t1, &rand_a);
        assert_eq!(init_acts.len(), 1);
        let WgAction::SendUdp { payload: init1, .. } = &init_acts[0] else { panic!() };
        assert_eq!((init1[0], init1.len()), (MSG_INITIATION, INIT_LEN));

        let cookie_acts = bob.on_udp([198, 51, 100, 1], 40000, init1, 1010, utc_t1, &rand_b);
        assert_eq!(cookie_acts.len(), 1);
        let WgAction::SendUdp { payload: cookie_pkt, .. } = &cookie_acts[0] else { panic!() };
        assert_eq!((cookie_pkt[0], cookie_pkt.len()), (MSG_COOKIE_REPLY, COOKIE_LEN));
        // Alice ingests cookie reply and re-initiates with valid mac2.
        alice.on_udp([203, 0, 113, 2], 51820, cookie_pkt, 1020, utc_t1, &rand_a);
        let retry_acts = alice.poll_timers(1030, utc_t1 + 1_000_000, &[0x55u8; 64]);
        assert_eq!(retry_acts.len(), 1);
        let WgAction::SendUdp { payload: init2, .. } = &retry_acts[0] else { panic!() };
        assert_ne!(&init2[132..148], &[0u8; 16], "mac2 populated from cookie");

        // 2. Bob accepts init2 (Type 1 -> Type 2), Alice finishes handshake & flushes queued pkt1 as Type 4.
        let resp_acts = bob.on_udp([198, 51, 100, 1], 40000, init2, 1040, utc_t1 + 1_000_000, &rand_b);
        assert_eq!(resp_acts.len(), 1);
        let WgAction::SendUdp { payload: resp, .. } = &resp_acts[0] else { panic!() };
        assert_eq!((resp[0], resp.len()), (MSG_RESPONSE, RESP_LEN));

        // TAI64N handshake replay rejection: replaying init2 to Bob produces nothing!
        assert!(bob.on_udp([198, 51, 100, 1], 40000, init2, 1045, utc_t1 + 1_000_000, &rand_b).is_empty());

        let flush_acts = alice.on_udp([203, 0, 113, 2], 51820, resp, 1050, utc_t1 + 2_000_000, &rand_a);
        assert_eq!(flush_acts.len(), 1);
        let WgAction::SendUdp { payload: t4_1, .. } = &flush_acts[0] else { panic!() };
        assert_eq!(t4_1[0], MSG_TRANSPORT);

        // Bob decrypts pkt1, promoting session and delivering exact trimmed inner IPv4!
        let deliv1 = bob.on_udp([198, 51, 100, 1], 40000, t4_1, 1060, utc_t1, &rand_b);
        assert_eq!(deliv1, vec![WgAction::DeliverInnerIp(pkt1.clone())]);

        // Duplicate Type 4 dropped by replay window!
        assert!(bob.on_udp([198, 51, 100, 1], 40000, t4_1, 1061, utc_t1, &rand_b).is_empty());

        // 3. Bidirectional return path Bob -> Alice + out-of-order delivery within 2048-window.
        let pkt_b1 = fake_ipv4([10, 99, 0, 1], [10, 99, 0, 2], b"bob-1");
        let pkt_b2 = fake_ipv4([10, 99, 0, 1], [10, 99, 0, 2], b"bob-2");
        let pkt_b3 = fake_ipv4([10, 99, 0, 1], [10, 99, 0, 2], b"bob-3");
        let WgAction::SendUdp { payload: tb1, .. } = &bob.encapsulate(&pkt_b1, 1100, utc_t1, &rand_b)[0] else { panic!() };
        let WgAction::SendUdp { payload: tb2, .. } = &bob.encapsulate(&pkt_b2, 1101, utc_t1, &rand_b)[0] else { panic!() };
        let WgAction::SendUdp { payload: tb3, .. } = &bob.encapsulate(&pkt_b3, 1102, utc_t1, &rand_b)[0] else { panic!() };
        // Deliver out-of-order: tb3, then tb1, then tb2, then duplicate tb1 rejected!
        assert_eq!(alice.on_udp([203, 0, 113, 2], 51820, tb3, 1110, utc_t1, &rand_a), vec![WgAction::DeliverInnerIp(pkt_b3)]);
        assert_eq!(alice.on_udp([203, 0, 113, 2], 51820, tb1, 1111, utc_t1, &rand_a), vec![WgAction::DeliverInnerIp(pkt_b1)]);
        assert_eq!(alice.on_udp([203, 0, 113, 2], 51820, tb2, 1112, utc_t1, &rand_a), vec![WgAction::DeliverInnerIp(pkt_b2)]);
        assert!(alice.on_udp([203, 0, 113, 2], 51820, tb1, 1113, utc_t1, &rand_a).is_empty());

        // 4. Reverse-path AllowedIPs spoofing rejected: Alice encrypts inner packet with unauthorized src IP.
        let spoof = fake_ipv4([10, 99, 0, 99], [10, 99, 0, 1], b"spoofed");
        let WgAction::SendUdp { payload: t_spoof, .. } = &alice.encapsulate(&spoof, 1200, utc_t1, &rand_a)[0] else { panic!() };
        assert!(bob.on_udp([198, 51, 100, 1], 40000, t_spoof, 1210, utc_t1, &rand_b).is_empty(), "spoofed inner src_ip rejected");

        // 5. 180s session expiry: poll_timers after REJECT_AFTER_TIME_MS clears sessions; old packets rejected!
        let _ = bob.poll_timers(1040 + REJECT_AFTER_TIME_MS + 1, utc_t1, &rand_b);
        let pkt_late = fake_ipv4([10, 99, 0, 2], [10, 99, 0, 1], b"too-late");
        let WgAction::SendUdp { payload: t_late, .. } = &alice.encapsulate(&pkt_late, 1300, utc_t1, &rand_a)[0] else { panic!() };
        assert!(bob.on_udp([198, 51, 100, 1], 40000, t_late, 1040 + REJECT_AFTER_TIME_MS + 10, utc_t1, &rand_b).is_empty(), "expired session rejects transport");
    }
}
