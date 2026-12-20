//! Full RFC 8445 ICE agent with RFC 7675 consent freshness, RFC 8838 trickle ICE,
//! outbound STUN pacing (`Ta >= 25 ms`), and strict SSRF / port-scan target filtering.

use crate::turn::{
    stun_begin, stun_error_code, stun_put_attr, stun_put_fingerprint, stun_put_integrity,
};
use makepad_network::{
    lan,
    p2p::stun::{self, attr, Class, BINDING},
    tls::os_random,
};
use std::{
    collections::VecDeque,
    net::{IpAddr, Ipv4Addr, SocketAddr},
};

pub const MAX_ICE_SERVERS: usize = 8;
pub const MAX_REMOTE_CANDIDATES: usize = 128;
pub const MAX_CHECK_PAIRS: usize = 128;
pub const MIN_CHECK_PACING_MS: u64 = 25;
pub const CONSENT_INTERVAL_MS: u64 = 5_000;
pub const CONSENT_TIMEOUT_MS: u64 = 30_000;
/// A consent check that is not answered is followed by others at this pace, and after some of them
/// the path counts as disconnected.
const CONSENT_RETRY_MS: u64 = 1_000;
pub const CONSENT_DISCONNECTED_MS: u64 = CONSENT_INTERVAL_MS + 3 * CONSENT_RETRY_MS;
const CHECK_RTO_MS: u64 = 500;
/// A peer that named no address may still reach ours. Its checks come 0, 0.5, 1.5, 3.5 and 7.5 s
/// after it heard of us.
const PEER_CHECKS_MS: u64 = 10_000;
const MAX_CHECK_RETRIES: u8 = 7;
/// A pair that did not answer this many checks counts as silent, though more follow.
const SILENT_CHECKS: u8 = 5;

/// Sorted restricted ports blocked for outbound ICE/STUN/TURN traffic:
/// port 0, all 83 WHATWG Fetch §2.9 bad ports (`libs/web/net`), HTTP 80, and infrastructure ports.
const BLOCKED_ICE_PORTS: &[u16] = &[
    0, 1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 80, 81, 87,
    88, 95, 101, 102, 103, 104, 109, 110, 111, 113, 115, 117, 119, 123, 135, 137, 138, 139, 143,
    161, 162, 179, 389, 427, 465, 512, 513, 514, 515, 526, 530, 531, 532, 540, 548, 554, 556, 563,
    587, 601, 636, 989, 990, 993, 995, 1719, 1720, 1723, 1900, 2049, 3659, 4045, 4190, 5060, 5061,
    5353, 6000, 6379, 6566, 6665, 6666, 6667, 6668, 6669, 6679, 6697, 10080, 11211,
];

/// Security policy governing allowed outbound ICE/STUN/TURN destinations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IceSecurityPolicy {
    pub allow_loopback_ice: bool,
    pub allow_private_ice: bool,
    pub enforce_lan_guard: bool,
}

impl Default for IceSecurityPolicy {
    fn default() -> Self {
        Self { allow_loopback_ice: false, allow_private_ice: false, enforce_lan_guard: true }
    }
}

pub fn is_blocked_ice_port(port: u16) -> bool {
    BLOCKED_ICE_PORTS.binary_search(&port).is_ok()
}

pub fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_private() || (a == 100 && (64..=127).contains(&b))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_ip(IpAddr::V4(v4));
            }
            (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

/// Hard-blocks `0.0.0.0/8`, `::`, link-local & cloud metadata (`169.254.0.0/16`, `fe80::/10`),
/// multicast, broadcast, and IPv4-mapped IPv6 bypasses; gates loopback and private RFC1918/ULA.
pub fn is_ip_allowed(ip: IpAddr, policy: &IceSecurityPolicy) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            if a == 0 || v4.is_link_local() || v4.is_multicast() || v4.is_broadcast()
                || a >= 240 || (a == 192 && b == 0 && c == 0)
            {
                return false;
            }
            if v4.is_loopback() {
                return policy.allow_loopback_ice;
            }
            if is_private_ip(IpAddr::V4(v4)) {
                return policy.allow_private_ice && (!policy.enforce_lan_guard || lan::allowed());
            }
            true
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_ip_allowed(IpAddr::V4(v4), policy);
            }
            let s0 = v6.segments()[0];
            if v6.is_unspecified() || (s0 & 0xffc0) == 0xfe80 || (s0 & 0xffc0) == 0xfec0 || v6.is_multicast() {
                return false;
            }
            if v6.is_loopback() {
                return policy.allow_loopback_ice;
            }
            if (s0 & 0xfe00) == 0xfc00 {
                return policy.allow_private_ice && (!policy.enforce_lan_guard || lan::allowed());
            }
            true
        }
    }
}

/// Hard SSRF & port-scan gate checked before ANY outbound STUN, TURN, or ICE packet is sent.
pub fn is_target_allowed(addr: SocketAddr, policy: &IceSecurityPolicy) -> bool {
    !is_blocked_ice_port(addr.port()) && is_ip_allowed(addr.ip(), policy)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IceRole { Controlling, Controlled }

impl IceRole {
    pub fn flipped(self) -> Self {
        match self { Self::Controlling => Self::Controlled, Self::Controlled => Self::Controlling }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandidateKind { Host, Srflx, Prflx, Relay }

impl CandidateKind {
    pub fn type_preference(self) -> u32 {
        match self { Self::Host => 126, Self::Prflx => 110, Self::Srflx => 100, Self::Relay => 0 }
    }
    pub fn as_sdp(self) -> &'static str {
        match self { Self::Host => "host", Self::Srflx => "srflx", Self::Prflx => "prflx", Self::Relay => "relay" }
    }
    pub fn parse_sdp(s: &str) -> Option<Self> {
        [Self::Host, Self::Srflx, Self::Prflx, Self::Relay].into_iter().find(|k| s.eq_ignore_ascii_case(k.as_sdp()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IceCandidate {
    pub foundation: String,
    pub component: u8,
    pub priority: u32,
    pub addr: SocketAddr,
    pub kind: CandidateKind,
    pub related_addr: Option<SocketAddr>,
    pub mdns_host: Option<String>,
}

impl IceCandidate {
    pub fn compute_priority(kind: CandidateKind, local_pref: u16, component: u8) -> u32 {
        let comp = u32::from(component.clamp(1, 255));
        (kind.type_preference() << 24) | (u32::from(local_pref) << 8) | (256 - comp)
    }

    pub fn new(kind: CandidateKind, addr: SocketAddr, local_pref: u16) -> Self {
        let f_kind = match kind { CandidateKind::Host => '1', CandidateKind::Srflx => '2', CandidateKind::Prflx => '3', CandidateKind::Relay => '4' };
        let f_fam = match addr.ip() { IpAddr::V4(_) => '4', IpAddr::V6(_) => '6' };
        Self {
            foundation: format!("{f_kind}{f_fam}"),
            component: 1,
            priority: Self::compute_priority(kind, local_pref, 1),
            addr,
            kind,
            related_addr: None,
            mdns_host: None,
        }
    }

    pub fn to_sdp_value(&self) -> String {
        let host = self.mdns_host.clone().unwrap_or_else(|| self.addr.ip().to_string());
        let mut s = format!("candidate:{} {} udp {} {} {} typ {}", self.foundation, self.component, self.priority, host, self.addr.port(), self.kind.as_sdp());
        if let Some(rel) = self.related_addr {
            s.push_str(&format!(" raddr {} rport {}", rel.ip(), rel.port()));
        }
        s
    }

    pub fn parse_sdp(line: &str) -> Option<Self> {
        let body = line.trim().strip_prefix("a=candidate:").or_else(|| line.trim().strip_prefix("candidate:"))?;
        let parts: Vec<&str> = body.split_whitespace().collect();
        if parts.len() < 8 || parts[0].is_empty() || parts[0].len() > 32 || !parts[2].eq_ignore_ascii_case("udp") || !parts[6].eq_ignore_ascii_case("typ") {
            return None;
        }
        let component: u8 = parts[1].parse().ok()?;
        if component == 0 { return None; }
        let priority: u32 = parts[3].parse().ok()?;
        let port: u16 = parts[5].parse().ok()?;
        let kind = CandidateKind::parse_sdp(parts[7])?;
        let (addr, mdns_host) = if let Ok(ip) = parts[4].parse::<IpAddr>() {
            (SocketAddr::new(ip, port), None)
        } else if crate::mdns::is_mdns_hostname(parts[4]) {
            (SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port), Some(parts[4].to_string()))
        } else {
            return None;
        };
        let (mut raddr_ip, mut rport) = (None, None);
        let mut idx = 8;
        while idx + 1 < parts.len() {
            match parts[idx] {
                "raddr" => raddr_ip = parts[idx + 1].parse().ok(),
                "rport" => rport = parts[idx + 1].parse().ok(),
                _ => {}
            }
            idx += 2;
        }
        Some(Self {
            foundation: parts[0].to_string(),
            component,
            priority,
            addr,
            kind,
            related_addr: raddr_ip.zip(rport).map(|(ip, p)| SocketAddr::new(ip, p)),
            mdns_host,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairState { Waiting, InProgress, Succeeded, Failed }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IceAgentState { New, Checking, Connected, Completed, Disconnected, Failed }

#[derive(Clone, Debug, Default)]
pub struct IceStats {
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub checks_sent: u64,
    pub checks_received: u64,
    pub blocked_targets: u64,
    pub current_rtt_ms: Option<u64>,
    pub nominated_remote: Option<SocketAddr>,
}

/// The connectivity and consent checks of one pair.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PairChecks {
    pub requests_sent: u64,
    pub responses_received: u64,
    pub requests_received: u64,
    pub responses_sent: u64,
    pub current_rtt_ms: Option<u64>,
    pub total_rtt_ms: u64,
}

/// A candidate pair as statistics know it.
#[derive(Clone, Debug)]
pub struct PairInfo {
    /// Numbers the pairs of an agent, across restarts.
    pub serial: u64,
    pub remote: IceCandidate,
    pub priority: u64,
    pub state: PairState,
    pub nominated: bool,
    pub checks: PairChecks,
}

#[derive(Clone, Debug)]
struct CandidatePair {
    serial: u64,
    checks: PairChecks,
    local_priority: u32,
    remote: IceCandidate,
    pair_priority: u64,
    state: PairState,
    nominated: bool,
    tx_id: Option<[u8; 12]>,
    last_sent_ms: u64,
    retries: u8,
    sent_nominate: bool,
}

fn compute_pair_priority(role: IceRole, local_prio: u32, remote_prio: u32) -> u64 {
    let (g, d) = match role {
        IceRole::Controlling => (u64::from(local_prio), u64::from(remote_prio)),
        IceRole::Controlled => (u64::from(remote_prio), u64::from(local_prio)),
    };
    (g.min(d) << 32) + 2 * g.max(d) + u64::from(g > d)
}

fn build_ice_request(tx: &[u8; 12], user: &str, pwd: &str, prio: u32, role: IceRole, tb: u64, nominate: bool) -> Vec<u8> {
    let mut pkt = stun_begin(BINDING, Class::Request, tx, 112);
    stun_put_attr(&mut pkt, attr::USERNAME, user.as_bytes());
    stun_put_attr(&mut pkt, attr::PRIORITY, &prio.to_be_bytes());
    let role_attr = if role == IceRole::Controlling { attr::ICE_CONTROLLING } else { attr::ICE_CONTROLLED };
    stun_put_attr(&mut pkt, role_attr, &tb.to_be_bytes());
    if nominate { stun_put_attr(&mut pkt, attr::USE_CANDIDATE, &[]); }
    stun_put_integrity(&mut pkt, pwd.as_bytes());
    stun_put_fingerprint(&mut pkt);
    pkt
}

fn build_ice_error(tx: &[u8; 12], code: u16, reason: &str, key: &[u8]) -> Vec<u8> {
    let mut pkt = stun_begin(BINDING, Class::Error, tx, 80);
    let mut err = Vec::with_capacity(4 + reason.len());
    err.extend_from_slice(&[0, 0, ((code / 100) as u8) & 0x07, (code % 100) as u8]);
    err.extend_from_slice(reason.as_bytes());
    stun_put_attr(&mut pkt, attr::ERROR_CODE, &err);
    stun_put_integrity(&mut pkt, key);
    stun_put_fingerprint(&mut pkt);
    pkt
}

#[derive(Clone, Debug)]
struct StunGatherReq {
    server: SocketAddr,
    tx: [u8; 12],
    last_sent_ms: u64,
    retries: u8,
    done: bool,
}

/// Full RFC 8445 sans-IO ICE agent.
pub struct IceFull {
    role: IceRole,
    tie_breaker: u64,
    local_ufrag: String,
    local_pwd: String,
    remote_ufrag: Option<String>,
    remote_pwd: Option<String>,
    policy: IceSecurityPolicy,
    local_candidates: Vec<IceCandidate>,
    remote_candidates: Vec<IceCandidate>,
    remote_eoc: bool,
    pairs: Vec<CandidatePair>,
    nominated_idx: Option<usize>,
    state: IceAgentState,
    stun_servers: Vec<StunGatherReq>,
    immediate_tx: VecDeque<(SocketAddr, Vec<u8>)>,
    last_check_sent_ms: Option<u64>,
    last_consent_ms: Option<u64>,
    /// Since when the peer has told all and there is no pair to check.
    alone_since_ms: Option<u64>,
    /// Nothing came over the path in use for `CONSENT_DISCONNECTED_MS`.
    silent: bool,
    /// The consent checks without an answer, and when they left.
    consent_txs: Vec<([u8; 12], u64)>,
    next_consent_due_ms: u64,
    srflx_discovered: Vec<IceCandidate>,
    tx_counter: u64,
    next_serial: u64,
    stats: IceStats,
}

impl IceFull {
    pub fn new(role: IceRole, local_ufrag: String, local_pwd: String, tie_breaker: u64, policy: IceSecurityPolicy) -> Self {
        Self {
            role, tie_breaker, local_ufrag, local_pwd,
            remote_ufrag: None, remote_pwd: None, policy,
            local_candidates: Vec::new(), remote_candidates: Vec::new(), remote_eoc: false,
            pairs: Vec::new(), nominated_idx: None, state: IceAgentState::New,
            stun_servers: Vec::new(), immediate_tx: VecDeque::new(),
            last_check_sent_ms: None, last_consent_ms: None, alone_since_ms: None, silent: false, consent_txs: Vec::new(),
            next_consent_due_ms: 0, srflx_discovered: Vec::new(), tx_counter: 1, next_serial: 1,
            stats: IceStats::default(),
        }
    }

    pub fn role(&self) -> IceRole { self.role }
    pub fn set_role(&mut self, role: IceRole) {
        if self.role != role {
            self.role = role;
            self.sort_pairs_preserving_nomination();
        }
    }
    pub fn state(&self) -> IceAgentState { self.state }
    pub fn policy(&self) -> &IceSecurityPolicy { &self.policy }
    pub fn stats(&self) -> &IceStats { &self.stats }
    pub fn local_candidates(&self) -> &[IceCandidate] { &self.local_candidates }
    pub fn take_discovered_srflx(&mut self) -> Vec<IceCandidate> { std::mem::take(&mut self.srflx_discovered) }
    pub fn nominated_remote(&self) -> Option<SocketAddr> {
        self.nominated_idx.and_then(|i| self.pairs.get(i)).map(|p| p.remote.addr)
    }

    /// The pairs of this ICE generation, the best first.
    pub fn pairs(&self) -> impl Iterator<Item = PairInfo> + '_ {
        self.pairs.iter().map(|p| PairInfo {
            serial: p.serial, remote: p.remote.clone(), priority: p.pair_priority, state: p.state, nominated: p.nominated, checks: p.checks,
        })
    }

    /// Adds a pair with `remote`, to be checked.
    fn push_pair(&mut self, remote: IceCandidate) {
        let local_priority = self.best_local_priority();
        self.pairs.push(CandidatePair {
            serial: self.next_serial, checks: PairChecks::default(), local_priority,
            pair_priority: compute_pair_priority(self.role, local_priority, remote.priority),
            remote, state: PairState::Waiting, nominated: false, tx_id: None,
            last_sent_ms: 0, retries: 0, sent_nominate: false,
        });
        self.next_serial += 1;
    }

    /// Takes the round trip of an answered check.
    fn note_response(&mut self, idx: usize, rtt_ms: u64) {
        self.stats.current_rtt_ms = Some(rtt_ms);
        let checks = &mut self.pairs[idx].checks;
        checks.responses_received += 1;
        checks.current_rtt_ms = Some(rtt_ms);
        checks.total_rtt_ms += rtt_ms;
    }

    pub fn set_remote_credentials(&mut self, ufrag: String, pwd: String) {
        self.remote_ufrag = Some(ufrag);
        self.remote_pwd = Some(pwd);
        if !self.pairs.is_empty() && self.state == IceAgentState::New {
            self.state = IceAgentState::Checking;
        }
    }

    pub fn restart(&mut self, new_ufrag: String, new_pwd: String) {
        self.local_ufrag = new_ufrag;
        self.local_pwd = new_pwd;
        self.remote_ufrag = None;
        self.remote_pwd = None;
        self.remote_candidates.clear();
        self.remote_eoc = false;
        self.pairs.clear();
        self.nominated_idx = None;
        self.last_consent_ms = None;
        self.alone_since_ms = None;
        self.silent = false;
        self.consent_txs.clear();
        self.state = IceAgentState::New;
        self.stats.nominated_remote = None;
    }

    pub fn add_local_candidate(&mut self, cand: IceCandidate) {
        if self.local_candidates.len() >= 32 || self.local_candidates.iter().any(|c| c.addr == cand.addr && c.kind == cand.kind) {
            return;
        }
        self.local_candidates.push(cand);
        self.rebuild_missing_pairs();
    }

    pub fn add_stun_server(&mut self, server: SocketAddr) -> bool {
        if self.stun_servers.len() >= MAX_ICE_SERVERS { return false; }
        if !is_target_allowed(server, &self.policy) {
            self.stats.blocked_targets = self.stats.blocked_targets.saturating_add(1);
            return false;
        }
        if self.stun_servers.iter().any(|s| s.server == server) { return true; }
        let tx = self.next_tx_id();
        self.stun_servers.push(StunGatherReq { server, tx, last_sent_ms: 0, retries: 0, done: false });
        true
    }

    pub fn add_remote_candidate(&mut self, cand: IceCandidate) -> bool {
        if self.remote_candidates.len() >= MAX_REMOTE_CANDIDATES { return false; }
        if !is_target_allowed(cand.addr, &self.policy) {
            self.stats.blocked_targets = self.stats.blocked_targets.saturating_add(1);
            return false;
        }
        if self.remote_candidates.iter().any(|c| c.addr == cand.addr) {
            // The peer's checks may come before its candidates: now it has told what this one is.
            for known in self.remote_candidates.iter_mut().chain(self.pairs.iter_mut().map(|p| &mut p.remote)) {
                if known.addr == cand.addr && known.kind == CandidateKind::Prflx { *known = cand.clone(); }
            }
            return true;
        }
        self.remote_candidates.push(cand);
        self.rebuild_missing_pairs();
        if self.remote_ufrag.is_some() && self.state == IceAgentState::New && !self.pairs.is_empty() {
            self.state = IceAgentState::Checking;
        }
        self.recompute_state();
        true
    }

    pub fn end_of_remote_candidates(&mut self) {
        self.remote_eoc = true;
        self.recompute_state();
    }

    /// Nothing can be sent or heard: over once no more of the peer's candidates can come.
    pub fn give_up(&mut self) {
        if self.remote_eoc && self.nominated_idx.is_none() { self.state = IceAgentState::Failed; }
    }

    pub fn note_authenticated_traffic(&mut self, from: SocketAddr, now_ms: u64) {
        if self.nominated_remote() == Some(from) { self.note_peer(now_ms); }
    }

    /// The peer was heard on the path in use.
    fn note_peer(&mut self, now_ms: u64) {
        self.last_consent_ms = Some(now_ms);
        self.silent = false;
        self.recompute_state();
    }

    /// The pair at `idx` is the path from now on.
    fn nominate(&mut self, idx: usize, now_ms: u64) {
        self.nominated_idx = Some(idx);
        self.stats.nominated_remote = self.nominated_remote();
        self.next_consent_due_ms = now_ms.saturating_add(CONSENT_INTERVAL_MS);
        self.note_peer(now_ms);
    }

    fn next_tx_id(&mut self) -> [u8; 12] {
        let mut tx = [0u8; 12];
        if os_random(&mut tx).is_err() {
            let n = self.tx_counter;
            self.tx_counter = self.tx_counter.wrapping_add(1);
            tx[..8].copy_from_slice(&n.to_be_bytes());
            tx[8..12].copy_from_slice(&(self.tie_breaker as u32).to_be_bytes());
        }
        tx
    }

    fn best_local_priority(&self) -> u32 {
        self.local_candidates.iter().map(|c| c.priority).max()
            .unwrap_or_else(|| IceCandidate::compute_priority(CandidateKind::Host, 65535, 1))
    }

    fn rebuild_missing_pairs(&mut self) {
        for i in 0..self.remote_candidates.len() {
            if self.pairs.len() >= MAX_CHECK_PAIRS { break; }
            let remote = &self.remote_candidates[i];
            if !self.pairs.iter().any(|p| p.remote.addr == remote.addr) { self.push_pair(remote.clone()); }
        }
        self.sort_pairs_preserving_nomination();
    }

    fn sort_pairs_preserving_nomination(&mut self) {
        let nom_addr = self.nominated_remote();
        for p in &mut self.pairs {
            p.pair_priority = compute_pair_priority(self.role, p.local_priority, p.remote.priority);
        }
        self.pairs.sort_by(|a, b| b.pair_priority.cmp(&a.pair_priority));
        self.nominated_idx = nom_addr.and_then(|addr| self.pairs.iter().position(|p| p.remote.addr == addr));
    }

    fn recompute_state(&mut self) {
        if self.state == IceAgentState::Failed { return; }
        let all = |is: fn(&CandidatePair) -> bool| self.pairs.iter().all(is);
        self.state = if self.nominated_idx.is_some() {
            let done = self.remote_eoc && all(|p| matches!(p.state, PairState::Succeeded | PairState::Failed));
            if self.silent { IceAgentState::Disconnected } else if done { IceAgentState::Completed } else { IceAgentState::Connected }
        } else if self.pairs.is_empty() {
            return;
        } else if all(|p| p.state == PairState::Failed) {
            // More candidates may come as long as the peer has not told that these were all.
            if self.remote_eoc { IceAgentState::Failed } else { IceAgentState::Disconnected }
        } else if all(|p| p.state == PairState::Failed || (p.state == PairState::InProgress && p.retries >= SILENT_CHECKS)) {
            IceAgentState::Disconnected
        } else if self.state == IceAgentState::Disconnected {
            IceAgentState::Checking
        } else {
            return;
        };
    }

    /// Processes an incoming STUN packet from `from` at `now_ms`. Never panics on hostile bytes.
    pub fn receive_stun(&mut self, packet: &[u8], from: SocketAddr, now_ms: u64) {
        self.stats.bytes_received = self.stats.bytes_received.saturating_add(packet.len() as u64);
        let Ok(msg) = stun::parse(packet) else { return; };
        if msg.method != BINDING { return; }
        match msg.class {
            Class::Request => self.handle_request(packet, &msg, from, now_ms),
            Class::Success => self.handle_success(packet, &msg, now_ms),
            Class::Error => self.handle_error(packet, &msg),
            Class::Indication => {}
        }
    }

    fn handle_request(&mut self, packet: &[u8], msg: &stun::Message, from: SocketAddr, now_ms: u64) {
        if !is_target_allowed(from, &self.policy) {
            self.stats.blocked_targets = self.stats.blocked_targets.saturating_add(1);
            return;
        }
        let Some(peer_ufrag) = msg.username().and_then(|u| u.strip_prefix(&self.local_ufrag)).and_then(|r| r.strip_prefix(':')) else { return; };
        if self.remote_ufrag.as_ref().is_some_and(|e| e != peer_ufrag)
            || !stun::check_integrity(packet, self.local_pwd.as_bytes())
            || (msg.has(attr::FINGERPRINT) && !stun::check_fingerprint(packet))
        {
            return;
        }
        self.stats.checks_received = self.stats.checks_received.saturating_add(1);

        // RFC 8445 §7.3.1.1 role conflict resolution.
        if let Some(tb) = msg.get(attr::ICE_CONTROLLING).and_then(|b| <[u8; 8]>::try_from(b).ok()).map(u64::from_be_bytes) {
            if self.role == IceRole::Controlling {
                if self.tie_breaker >= tb {
                    let err = build_ice_error(&msg.transaction, 487, "Role Conflict", self.local_pwd.as_bytes());
                    self.enqueue_immediate(from, err);
                    return;
                }
                self.role = IceRole::Controlled;
                self.sort_pairs_preserving_nomination();
            }
        } else if let Some(tb) = msg.get(attr::ICE_CONTROLLED).and_then(|b| <[u8; 8]>::try_from(b).ok()).map(u64::from_be_bytes) {
            if self.role == IceRole::Controlled {
                if self.tie_breaker < tb {
                    let err = build_ice_error(&msg.transaction, 487, "Role Conflict", self.local_pwd.as_bytes());
                    self.enqueue_immediate(from, err);
                    return;
                }
                self.role = IceRole::Controlling;
                self.sort_pairs_preserving_nomination();
            }
        }

        self.enqueue_immediate(from, stun::binding_success(&msg.transaction, from, self.local_pwd.as_bytes()));

        let idx = if let Some(i) = self.pairs.iter().position(|p| p.remote.addr == from) {
            i
        } else if self.pairs.len() < MAX_CHECK_PAIRS && self.remote_candidates.len() < MAX_REMOTE_CANDIDATES {
            let prio = msg.get(attr::PRIORITY).and_then(|b| <[u8; 4]>::try_from(b).ok()).map(u32::from_be_bytes)
                .unwrap_or_else(|| IceCandidate::compute_priority(CandidateKind::Prflx, 65535, 1));
            let mut prflx = IceCandidate::new(CandidateKind::Prflx, from, 65535);
            prflx.priority = prio;
            self.remote_candidates.push(prflx.clone());
            self.push_pair(prflx);
            self.pairs.len() - 1
        } else {
            return;
        };

        self.pairs[idx].checks.requests_received += 1;
        self.pairs[idx].checks.responses_sent += 1;
        if msg.has(attr::USE_CANDIDATE) && self.role == IceRole::Controlled {
            self.pairs[idx].nominated = true;
            self.pairs[idx].state = PairState::Succeeded;
            self.nominate(idx, now_ms);
        } else if self.nominated_remote() == Some(from) {
            self.note_peer(now_ms);
        }
    }

    fn handle_success(&mut self, packet: &[u8], msg: &stun::Message, now_ms: u64) {
        if let Some(req) = self.stun_servers.iter_mut().find(|s| !s.done && s.tx == msg.transaction) {
            if let Some(mapped) = msg.xor_mapped_address() {
                req.done = true;
                let mut cand = IceCandidate::new(CandidateKind::Srflx, mapped, 65535);
                cand.related_addr = self.local_candidates.first().map(|c| c.addr);
                self.srflx_discovered.push(cand.clone());
                self.add_local_candidate(cand);
            }
            return;
        }
        let Some(remote_pwd) = &self.remote_pwd else { return; };
        if !stun::check_integrity(packet, remote_pwd.as_bytes())
            || (msg.has(attr::FINGERPRINT) && !stun::check_fingerprint(packet))
        {
            return;
        }
        if let Some((_, sent_ms)) = self.consent_txs.iter().find(|(tx, _)| *tx == msg.transaction).copied() {
            self.consent_txs.clear();
            self.next_consent_due_ms = now_ms.saturating_add(CONSENT_INTERVAL_MS);
            if let Some(i) = self.nominated_idx { self.note_response(i, now_ms.saturating_sub(sent_ms)); }
            self.note_peer(now_ms);
            return;
        }
        let Some(idx) = self.pairs.iter().position(|p| p.tx_id == Some(msg.transaction)) else { return; };
        self.note_response(idx, now_ms.saturating_sub(self.pairs[idx].last_sent_ms));
        self.pairs[idx].tx_id = None;
        self.pairs[idx].state = PairState::Succeeded;
        if self.role == IceRole::Controlling {
            if self.pairs[idx].sent_nominate {
                self.pairs[idx].nominated = true;
                self.nominate(idx, now_ms);
            } else if self.nominated_idx.is_none() {
                self.pairs[idx].sent_nominate = true;
                self.pairs[idx].state = PairState::Waiting;
                self.pairs[idx].retries = 0;
            }
        } else if self.pairs[idx].nominated {
            self.nominate(idx, now_ms);
        }
        self.recompute_state();
    }

    fn handle_error(&mut self, packet: &[u8], msg: &stun::Message) {
        let Some(remote_pwd) = &self.remote_pwd else { return; };
        if !stun::check_integrity(packet, remote_pwd.as_bytes()) { return; }
        let Some(idx) = self.pairs.iter().position(|p| p.tx_id == Some(msg.transaction)) else { return; };
        self.pairs[idx].tx_id = None;
        if stun_error_code(msg) == Some(487) {
            self.role = self.role.flipped();
            self.pairs[idx].state = PairState::Waiting;
            self.pairs[idx].sent_nominate = false;
            self.pairs[idx].retries = 0;
            self.sort_pairs_preserving_nomination();
        } else {
            self.pairs[idx].state = PairState::Failed;
            self.recompute_state();
        }
    }

    fn enqueue_immediate(&mut self, to: SocketAddr, pkt: Vec<u8>) {
        if self.immediate_tx.len() < 64 && is_target_allowed(to, &self.policy) {
            self.immediate_tx.push_back((to, pkt));
        }
    }

    /// Drives pacing (`Ta >= 25 ms`), retries, and RFC 7675 consent timeouts.
    pub fn poll_transmit(&mut self, now_ms: u64) -> Option<(SocketAddr, Vec<u8>)> {
        while let Some((to, pkt)) = self.immediate_tx.pop_front() {
            if is_target_allowed(to, &self.policy) {
                self.stats.bytes_sent = self.stats.bytes_sent.saturating_add(pkt.len() as u64);
                return Some((to, pkt));
            }
            self.stats.blocked_targets = self.stats.blocked_targets.saturating_add(1);
        }
        if let Some(last_consent) = self.last_consent_ms {
            let silent = now_ms.saturating_sub(last_consent);
            if silent >= CONSENT_TIMEOUT_MS {
                self.state = IceAgentState::Failed;
                self.nominated_idx = None;
                self.stats.nominated_remote = None;
                return None;
            } else if silent >= CONSENT_DISCONNECTED_MS && !self.silent {
                self.silent = true;
                self.recompute_state();
            }
        }
        if self.remote_eoc && self.pairs.is_empty() && now_ms >= *self.alone_since_ms.get_or_insert(now_ms) + PEER_CHECKS_MS {
            self.give_up();
        }
        if self.last_check_sent_ms.is_some_and(|last| now_ms.saturating_sub(last) < MIN_CHECK_PACING_MS) {
            return None;
        }
        for i in 0..self.stun_servers.len() {
            let s = &self.stun_servers[i];
            if s.done || s.retries >= 4 { continue; }
            if s.retries > 0 && now_ms.saturating_sub(s.last_sent_ms) < (CHECK_RTO_MS << s.retries.min(3)) { continue; }
            let server = s.server;
            if !is_target_allowed(server, &self.policy) {
                self.stun_servers[i].done = true;
                self.stats.blocked_targets = self.stats.blocked_targets.saturating_add(1);
                continue;
            }
            let tx = self.stun_servers[i].tx;
            self.stun_servers[i].last_sent_ms = now_ms;
            self.stun_servers[i].retries = self.stun_servers[i].retries.saturating_add(1);
            self.last_check_sent_ms = Some(now_ms);
            let mut pkt = stun_begin(BINDING, Class::Request, &tx, 28);
            stun_put_fingerprint(&mut pkt);
            self.stats.bytes_sent = self.stats.bytes_sent.saturating_add(pkt.len() as u64);
            return Some((server, pkt));
        }
        let (Some(ru), Some(rp)) = (&self.remote_ufrag, &self.remote_pwd) else { return None; };
        let (username, remote_pwd) = (format!("{ru}:{}", self.local_ufrag), rp.clone());
        if let Some(nom) = self.nominated_remote() {
            if now_ms >= self.next_consent_due_ms && is_target_allowed(nom, &self.policy) {
                let tx = self.next_tx_id();
                let pkt = build_ice_request(&tx, &username, &remote_pwd, self.best_local_priority(), self.role, self.tie_breaker, false);
                self.consent_txs.retain(|(_, sent)| now_ms.saturating_sub(*sent) < CONSENT_TIMEOUT_MS);
                self.consent_txs.push((tx, now_ms));
                if let Some(i) = self.nominated_idx { self.pairs[i].checks.requests_sent += 1; }
                self.next_consent_due_ms = now_ms.saturating_add(CONSENT_RETRY_MS);
                self.last_check_sent_ms = Some(now_ms);
                self.stats.checks_sent = self.stats.checks_sent.saturating_add(1);
                self.stats.bytes_sent = self.stats.bytes_sent.saturating_add(pkt.len() as u64);
                return Some((nom, pkt));
            }
        }
        for i in 0..self.pairs.len() {
            if self.pairs[i].state == PairState::InProgress {
                let rto = CHECK_RTO_MS << self.pairs[i].retries.saturating_sub(1).min(4);
                if now_ms.saturating_sub(self.pairs[i].last_sent_ms) >= rto {
                    if self.pairs[i].retries >= MAX_CHECK_RETRIES {
                        self.pairs[i].state = PairState::Failed;
                        self.pairs[i].tx_id = None;
                        self.recompute_state();
                        continue;
                    }
                    self.pairs[i].state = PairState::Waiting;
                }
            }
            if self.pairs[i].state == PairState::Waiting {
                let target = self.pairs[i].remote.addr;
                if !is_target_allowed(target, &self.policy) {
                    self.pairs[i].state = PairState::Failed;
                    self.stats.blocked_targets = self.stats.blocked_targets.saturating_add(1);
                    continue;
                }
                let tx = self.pairs[i].tx_id.unwrap_or_else(|| self.next_tx_id());
                let nominate = self.role == IceRole::Controlling && self.pairs[i].sent_nominate;
                let pkt = build_ice_request(&tx, &username, &remote_pwd, self.pairs[i].local_priority, self.role, self.tie_breaker, nominate);
                self.pairs[i].tx_id = Some(tx);
                self.pairs[i].state = PairState::InProgress;
                self.pairs[i].last_sent_ms = now_ms;
                self.pairs[i].checks.requests_sent += 1;
                self.pairs[i].retries = self.pairs[i].retries.saturating_add(1);
                self.last_check_sent_ms = Some(now_ms);
                if self.state == IceAgentState::New { self.state = IceAgentState::Checking; }
                self.recompute_state();
                self.stats.checks_sent = self.stats.checks_sent.saturating_add(1);
                self.stats.bytes_sent = self.stats.bytes_sent.saturating_add(pkt.len() as u64);
                return Some((target, pkt));
            }
        }
        None
    }

    pub fn next_timeout_ms(&self, now_ms: u64) -> Option<u64> {
        if !self.immediate_tx.is_empty() { return Some(now_ms); }
        let mut earliest: Option<u64> = None;
        let mut consider = |t: u64| earliest = Some(earliest.map_or(t, |e| e.min(t)));
        if let Some(last) = self.last_consent_ms {
            consider(self.next_consent_due_ms);
            consider(last.saturating_add(CONSENT_TIMEOUT_MS));
        }
        for p in &self.pairs {
            match p.state {
                PairState::Waiting => consider(self.last_check_sent_ms.map_or(now_ms, |t| t.saturating_add(MIN_CHECK_PACING_MS))),
                PairState::InProgress => consider(p.last_sent_ms.saturating_add(CHECK_RTO_MS << p.retries.saturating_sub(1).min(4))),
                _ => {}
            }
        }
        earliest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ice_full_role_conflict_and_nomination() {
        let policy = IceSecurityPolicy { allow_loopback_ice: true, allow_private_ice: false, enforce_lan_guard: false };
        let addr_a: SocketAddr = "127.0.0.1:41001".parse().unwrap();
        let addr_b: SocketAddr = "127.0.0.1:41002".parse().unwrap();
        let mut a = IceFull::new(IceRole::Controlling, "ufragA".into(), "passwordA_long_secret".into(), 0xFFFF_0000_0000_0001, policy);
        let mut b = IceFull::new(IceRole::Controlling, "ufragB".into(), "passwordB_long_secret".into(), 0x0000_0000_0000_0042, policy);
        a.set_remote_credentials("ufragB".into(), "passwordB_long_secret".into());
        b.set_remote_credentials("ufragA".into(), "passwordA_long_secret".into());
        let cand_a = IceCandidate::new(CandidateKind::Host, addr_a, 65535);
        let cand_b = IceCandidate::new(CandidateKind::Host, addr_b, 65535);
        a.add_local_candidate(cand_a.clone());
        b.add_local_candidate(cand_b.clone());
        assert!(a.add_remote_candidate(cand_b));
        assert!(b.add_remote_candidate(cand_a));
        let mut saw_487 = false;
        let mut now = 100u64;
        for _ in 0..30 {
            while let Some((to, pkt)) = b.poll_transmit(now) {
                assert_eq!(to, addr_a);
                a.receive_stun(&pkt, addr_b, now);
            }
            while let Some((to, pkt)) = a.poll_transmit(now) {
                assert_eq!(to, addr_b);
                if let Ok(m) = stun::parse(&pkt) {
                    if m.class == Class::Error && stun_error_code(&m) == Some(487) { saw_487 = true; }
                }
                b.receive_stun(&pkt, addr_a, now);
            }
            if matches!(a.state(), IceAgentState::Connected | IceAgentState::Completed)
                && matches!(b.state(), IceAgentState::Connected | IceAgentState::Completed)
            {
                break;
            }
            now += 30;
        }
        assert!(saw_487, "lower tie-breaker must receive 487 Role Conflict");
        assert_eq!(a.role(), IceRole::Controlling);
        assert_eq!(b.role(), IceRole::Controlled);
        assert_eq!(a.nominated_remote(), Some(addr_b));
        assert_eq!(b.nominated_remote(), Some(addr_a));
        // The search is over only when the peer has told of its last candidate.
        assert_eq!(a.state(), IceAgentState::Connected);
        a.end_of_remote_candidates();
        assert_eq!(a.state(), IceAgentState::Completed);
        // Checks that nobody answers: a lost path, which any one of the answers brings back.
        let mut checks = Vec::new();
        while a.state() == IceAgentState::Completed {
            now += 50;
            checks.extend(a.poll_transmit(now));
        }
        assert_eq!(a.state(), IceAgentState::Disconnected);
        assert!(checks.len() >= 3, "one lost check is no lost path");
        b.receive_stun(&checks[0].1, addr_a, now);
        while let Some((_, answer)) = b.poll_transmit(now) { a.receive_stun(&answer, addr_b, now); }
        assert_eq!(a.state(), IceAgentState::Completed);
        while a.poll_transmit(now + CONSENT_TIMEOUT_MS + 100).is_some() {}
        assert_eq!(a.state(), IceAgentState::Failed);
    }

    #[test]
    fn silent_candidates_fail_only_when_no_more_can_come() {
        let silent = |last: u8| IceCandidate::new(CandidateKind::Host, SocketAddr::from(([203, 0, 113, last], 10_100)), 65535);
        let mut a = IceFull::new(IceRole::Controlling, "u".into(), "p".into(), 1, IceSecurityPolicy::default());
        a.set_remote_credentials("v".into(), "q".into());
        assert!(a.add_remote_candidate(silent(1)));
        let mut now = 0;
        let mut until = |a: &mut IceFull, state| while a.state() != state {
            now += 50;
            assert!(now < 120_000, "never {state:?}");
            let _ = a.poll_transmit(now);
        };
        assert_eq!(a.state(), IceAgentState::Checking);
        until(&mut a, IceAgentState::Disconnected);
        assert!(a.add_remote_candidate(silent(2)));
        assert_eq!(a.state(), IceAgentState::Checking, "there is another to try");
        a.end_of_remote_candidates();
        until(&mut a, IceAgentState::Failed);
    }

    #[test]
    fn a_peer_without_candidates_has_time_to_reach_us() {
        let mut a = IceFull::new(IceRole::Controlled, "u".into(), "p".into(), 1, IceSecurityPolicy::default());
        a.set_remote_credentials("v".into(), "q".into());
        let wait = |a: &mut IceFull, from: u64, ms: u64| { for now in (from..from + ms).step_by(50) { assert!(a.poll_transmit(now).is_none()); } a.state() };
        assert_eq!(wait(&mut a, 0, 60_000), IceAgentState::New, "its candidates may still come");
        a.give_up();
        assert_eq!(a.state(), IceAgentState::New);
        a.end_of_remote_candidates();
        assert_eq!(wait(&mut a, 60_000, PEER_CHECKS_MS), IceAgentState::New, "so may its checks");
        assert_eq!(wait(&mut a, 60_000 + PEER_CHECKS_MS, 50), IceAgentState::Failed);
        a.restart("u2".into(), "p2".into());
        a.set_remote_credentials("v2".into(), "q2".into());
        a.end_of_remote_candidates();
        assert_eq!(wait(&mut a, 90_000, PEER_CHECKS_MS), IceAgentState::New, "a restart waits again");
    }
}
