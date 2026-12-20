//! The network side of one connection: its UDP socket, the candidates it gathers (host, STUN,
//! TURN, mDNS), the ICE checks over every path, and the path that carries media and data.

use crate::{
    configuration::IceServer,
    peer_state::IceGatheringState,
    privacy::{filter_local_candidate, is_resolved_server_ip_allowed, IceServerScheme},
    transport::{ServerFailure, TransportEvent, TransportInit},
    turn_tcp::TurnTcp,
};
use makepad_network::{
    p2p::stun,
    tls::os_random,
};
use makepad_web_types::rtc::IcePrivacyPolicy;
use makepad_webrtc::{
    ice_full::{
        is_target_allowed, CandidateKind, IceAgentState, IceCandidate, IceFull, IceRole, IceSecurityPolicy, PairInfo,
    },
    mdns::MdnsResolver,
    turn::{TurnClient, TurnInput, TurnState},
};
use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket},
    time::Duration,
    sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    thread,
};

type ResolvedServer = (IceServer, Option<(SocketAddr, Option<TcpStream>)>);

struct DnsRequest {
    servers: Vec<IceServer>,
    policy: IceSecurityPolicy,
    reply: SyncSender<ResolvedServer>,
}

/// Servers that have not answered by now are left out of the gathering.
const GATHERING_MS: u64 = 5_000;
/// A path is in use while checks arrive over it: two consent intervals and a little.
const PATH_LIFE_MS: u64 = 11_000;
/// How long the old path carries traffic while a restart looks for a new one.
const RESTART_MS: u64 = 30_000;
/// Checks without an end of the remote candidates give up after this long.
const CHECKING_MS: u64 = 30_000;
/// TURN permissions last 300 s (RFC 8656 section 9).
const PERMISSION_MS: u64 = 240_000;
const PERMISSION_PACING_MS: u64 = 25;
const MDNS_TRIES: u32 = 5;
/// W3C `errorCode` for a server that could not be reached.
const UNREACHED: u16 = 701;

/// Media and data, without the checks of ICE.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Traffic {
    pub packets_sent: u64,
    pub packets_received: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    /// On the clock of the transport thread.
    pub last_sent_s: Option<f64>,
    pub last_received_s: Option<f64>,
}

impl Traffic {
    fn sent(&mut self, bytes: usize, now: u64) {
        self.packets_sent += 1;
        self.bytes_sent += bytes as u64;
        self.last_sent_s = Some(now as f64 / 1000.0);
    }

    fn received(&mut self, bytes: usize, now: u64) {
        self.packets_received += 1;
        self.bytes_received += bytes as u64;
        self.last_received_s = Some(now as f64 / 1000.0);
    }
}

/// A candidate pair, for statistics.
#[derive(Clone, Debug)]
pub(crate) struct PairStats {
    pub info: PairInfo,
    pub selected: bool,
    pub relayed: bool,
    pub traffic: Traffic,
}

impl PairStats {
    pub fn id(&self) -> String { format!("CP{}", self.info.serial) }
}

/// A local candidate script knows, for statistics.
#[derive(Clone, Debug)]
pub(crate) struct LocalCandidate {
    pub serial: u32,
    pub candidate: IceCandidate,
    /// The server it came from.
    pub url: Option<String>,
}

impl LocalCandidate {
    pub fn id(&self) -> String { format!("IL{}", self.serial) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Path { Direct, Relay(usize) }

/// A TURN allocation and the peers it may talk to.
struct Relay {
    tcp: Option<TurnTcp>,
    client: TurnClient,
    url: String,
    /// Script heard that there is no allocation.
    reported: bool,
    /// Peers, and when their permission is due.
    permits: Vec<(SocketAddr, u64)>,
    next_permit: u64,
    /// Checks that wait for a permission, and until when.
    held: Vec<(SocketAddr, Vec<u8>, u64)>,
}

struct Gathering {
    /// Asks the STUN servers. It is not the agent, which a restart may reset in the meantime.
    stun: IceFull,
    stun_servers: Vec<StunServer>,
    /// Servers by name, with the address once it is known, or `None` if there is none.
    resolving: Option<Receiver<ResolvedServer>>,
    deadline: u64,
}

struct StunServer {
    addr: SocketAddr,
    url: String,
    answered: bool,
}

/// A remote candidate known by its mDNS name only.
struct Unresolved {
    name: String,
    cand: IceCandidate,
    asked: u32,
    ask_at: u64,
}

pub(crate) struct IcePaths {
    socket: UdpSocket,
    ipv6: Option<UdpSocket>,
    policy: IceSecurityPolicy,
    privacy: IcePrivacyPolicy,
    has_media_grant: bool,
    relay_only: bool,
    /// The same for the latest gathering: it holds once the generation it is for is in use.
    gathers_relays_only: bool,
    agent: IceFull,
    /// The passwords that sign the checks of either side.
    local_pwd: String,
    remote_pwd: Option<String>,
    mdns: MdnsResolver,
    unresolved: Vec<Unresolved>,
    remotes: Vec<SocketAddr>,
    remotes_ended: bool,
    checking_since: Option<u64>,
    host: Option<SocketAddr>,
    /// Random, so that they say nothing about the addresses behind them.
    foundations: [u32; 3],
    /// The candidates script was told about.
    found: Vec<LocalCandidate>,
    next_found: u32,
    gathering: Option<Gathering>,
    /// What the latest `gather` call is known as.
    round: u32,
    relays: Vec<Relay>,
    /// When each path last carried an authentic check.
    heard: HashMap<(SocketAddr, Path), u64>,
    /// The remote in use before a restart, and until when.
    before_restart: Option<(SocketAddr, u64)>,
    /// Everything on the socket.
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub traffic: Traffic,
    /// The part of each remote address.
    by_remote: HashMap<SocketAddr, Traffic>,
    /// Single lazily-spawned DNS worker reused across gatherings to prevent thread exhaustion.
    dns_tx: Option<SyncSender<DnsRequest>>,
    /// The remote in use at the last tick, and how often it changed.
    selected: Option<SocketAddr>,
    pub pair_changes: u64,
}

impl IcePaths {
    pub fn new(socket: UdpSocket, init: &TransportInit) -> Self {
        let mut random = [0u8; 12];
        let _ = os_random(&mut random);
        let word = |i: usize| u32::from_be_bytes([random[i], random[i + 1], random[i + 2], random[i + 3]]);
        let loopback = init.ice_security.allow_loopback_ice && !init.ice_security.allow_private_ice;
        let ip = if loopback { Ipv6Addr::LOCALHOST } else { Ipv6Addr::UNSPECIFIED };
        let ipv6 = UdpSocket::bind((ip, 0)).ok().filter(|s| s.set_nonblocking(true).is_ok());
        Self {
            socket, ipv6, policy: init.ice_security, privacy: init.ice_privacy,
            has_media_grant: init.has_media_grant, relay_only: init.relay_only, gathers_relays_only: init.relay_only,
            agent: IceFull::new(IceRole::Controlling, init.local_ufrag.clone(), init.local_pwd.clone(), init.tie_breaker, init.ice_security),
            local_pwd: init.local_pwd.clone(), remote_pwd: None, mdns: MdnsResolver::new(),
            unresolved: Vec::new(), remotes: Vec::new(), remotes_ended: false, checking_since: None,
            host: None, foundations: [word(0), word(4), word(8)], found: Vec::new(), next_found: 1, gathering: None, round: 0,
            relays: Vec::new(), heard: HashMap::new(), before_restart: None, bytes_sent: 0, bytes_received: 0,
            traffic: Traffic::default(), by_remote: HashMap::new(), dns_tx: None, selected: None, pair_changes: 0,
        }
    }

    pub fn state(&self) -> IceAgentState { self.agent.state() }
    pub fn role(&self) -> IceRole { self.agent.role() }
    pub fn is_nominated(&self) -> bool { self.agent.nominated_remote().is_some() }

    /// Where media and data go: the nominated remote, or while a restart looks for one, the last.
    pub fn peer(&self, now: u64) -> Option<SocketAddr> {
        self.agent.nominated_remote().or(self.before_restart.filter(|(_, until)| now < *until).map(|(addr, _)| addr))
    }

    /// A packet only the peer can have made arrived: as good as a consent check.
    pub fn note_authentic(&mut self, from: SocketAddr, bytes: usize, now: u64) {
        self.agent.note_authenticated_traffic(from, now);
        self.traffic.received(bytes, now);
        self.record_remote(from, |t| t.received(bytes, now));
    }

    fn record_remote(&mut self, addr: SocketAddr, update: impl FnOnce(&mut Traffic)) {
        if self.by_remote.len() >= 256 && !self.by_remote.contains_key(&addr) {
            let keep = self.agent.nominated_remote();
            self.by_remote.retain(|k, _| Some(*k) == keep || self.remotes.contains(k));
            if self.by_remote.len() >= 256 { return; }
        }
        update(self.by_remote.entry(addr).or_default());
    }

    pub fn pair_stats(&self, now: u64) -> Vec<PairStats> {
        let peer = self.agent.nominated_remote();
        self.agent.pairs().map(|info| {
            let to = info.remote.addr;
            let relayed = matches!(self.route(to, now), Path::Relay(_));
            PairStats { selected: peer == Some(to), relayed, traffic: self.by_remote.get(&to).copied().unwrap_or_default(), info }
        }).collect()
    }

    pub fn local_candidates(&self) -> Vec<LocalCandidate> { self.found.clone() }

    pub fn recv(&mut self, buf: &mut [u8]) -> Option<(usize, SocketAddr, Option<usize>)> {
        for (i, relay) in self.relays.iter_mut().enumerate() {
            let Some(tcp) = relay.tcp.as_mut().filter(|_| relay.client.state() != TurnState::Failed) else { continue };
            match tcp.read_packet(buf) {
                Ok(Some(n)) => return Some((n, relay.client.server(), Some(i))),
                Ok(None) => (),
                Err(err) => {
                    relay.client.transport_failed();
                    eprintln!("RTC: TURN TCP read failed: {err}");
                }
            }
        }
        if let Some((n, from)) = self.ipv6.as_ref().and_then(|v6| v6.recv_from(buf).ok()) {
            return Some((n, from, None));
        }
        self.socket.recv_from(buf).ok().map(|(n, from)| (n, from, None))
    }
    pub fn set_blocking(&self, blocking: bool) { let _ = self.socket.set_nonblocking(!blocking); }

    // ----- Local candidates -----

    /// Looks for local candidates, and repeats those of an earlier round that still hold.
    pub fn gather(&mut self, round: u32, servers: Vec<IceServer>, relay_only: bool, now: u64, out: &mut VecDeque<TransportEvent>) {
        self.round = round;
        self.gathers_relays_only = relay_only;
        if !self.is_nominated() { self.relay_only = relay_only; }
        out.push_back(TransportEvent::IceGathering(round, IceGatheringState::Gathering));
        let host = self.host_address();
        if host != self.host {
            // Another network: what servers said about the last one is void.
            self.host = host;
            self.found.clear();
            self.release_relays(now);
        }
        self.found.retain(|f| f.url.as_ref().is_none_or(|url| servers.iter().any(|s| s.url == *url)));
        let known = |kind: CandidateKind| self.found.iter().any(|f| f.candidate.kind == kind);
        let (look, stun) = (!relay_only && !known(CandidateKind::Host), !relay_only && !known(CandidateKind::Srflx));
        out.extend(self.found.iter().filter(|f| !relay_only || f.candidate.kind == CandidateKind::Relay)
            .map(|f| TransportEvent::LocalCandidate(round, f.clone())));
        // IPv6 on a routable interface. A loopback-only test transport
        // advertises its single configured IPv4 host.
        let v6 = self.ipv6.as_ref().and_then(|socket| {
            let bound = socket.local_addr().ok()?;
            if !bound.ip().is_unspecified() { return None; }
            let probe = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).ok()?;
            probe.connect((Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1), 9)).ok()?;
            let ip = probe.local_addr().ok()?.ip();
            (!ip.is_unspecified() && !ip.is_loopback()).then_some(SocketAddr::new(ip, bound.port()))
        });
        for addr in host.into_iter().chain(v6).filter(|_| look) {
            let name = if self.hides_addresses() && !addr.ip().is_loopback() { self.mdns.register_local(addr.ip()) } else { None };
            self.announce(self.candidate(CandidateKind::Host, addr), name, None, out);
        }
        self.relays.retain(|r| r.client.state() != TurnState::Failed);
        self.gathering = Some(Gathering {
            stun: IceFull::new(IceRole::Controlling, String::new(), String::new(), 0, self.policy),
            stun_servers: Vec::new(), resolving: None, deadline: now + GATHERING_MS,
        });
        let mut named = Vec::new();
        for s in servers {
            let ask = if s.scheme() == IceServerScheme::Stun { stun } else { !self.relays.iter().any(|r| r.url == s.url) };
            if !ask { continue; }
            match &s.at {
                Ok(at) if !at.tcp && at.host.parse::<IpAddr>().is_ok() => {
                    let addr = SocketAddr::new(at.host.parse().unwrap(), at.port);
                    self.contact(s, addr, None, now, out);
                }
                Ok(_) => named.push(s),
                Err(why) => self.server_failed(s.url, UNREACHED, why, false, out),
            }
        }
        if !named.is_empty() {
            // Reuse one bounded DNS worker per IcePaths so offer/rollback loops cannot spawn unbounded threads.
            if self.dns_tx.is_none() {
                let (job_tx, job_rx) = mpsc::sync_channel::<DnsRequest>(2);
                if thread::Builder::new().name("makepad-webrtc-dns".into()).spawn(move || {
                    while let Ok(req) = job_rx.recv() {
                        for s in req.servers {
                            let Ok(at) = &s.at else { continue };
                            let endpoint = (at.host.as_str(), at.port).to_socket_addrs().ok().and_then(|mut addresses| {
                                let addr = addresses.find(|a| is_resolved_server_ip_allowed(a.ip(), a.port(), &req.policy))?;
                                let stream = if at.tcp {
                                    let stream = TcpStream::connect_timeout(&addr, Duration::from_millis(GATHERING_MS)).ok()?;
                                    stream.set_nonblocking(true).ok()?;
                                    Some(stream)
                                } else { None };
                                Some((addr, stream))
                            });
                            if req.reply.send((s, endpoint)).is_err() { break; }
                        }
                    }
                }).is_ok() {
                    self.dns_tx = Some(job_tx);
                }
            }
            let (tx, rx) = mpsc::sync_channel(named.len().max(1));
            let urls: Vec<String> = named.iter().map(|s| s.url.clone()).collect();
            let sent = match self.dns_tx.as_ref() {
                Some(dns_tx) => match dns_tx.try_send(DnsRequest { servers: named, policy: self.policy, reply: tx }) {
                    Ok(()) => true,
                    Err(TrySendError::Disconnected(_)) => { self.dns_tx = None; false }
                    Err(TrySendError::Full(_)) => false,
                },
                None => false,
            };
            if sent {
                if let Some(g) = &mut self.gathering { g.resolving = Some(rx); }
            } else {
                for url in urls {
                    self.server_failed(url, UNREACHED, "DNS resolver busy or unavailable", false, out);
                }
            }
        }
        self.drive_gathering(now, out);
    }

    fn hides_addresses(&self) -> bool { self.privacy != IcePrivacyPolicy::Full && !self.has_media_grant }

    /// The address peers on the same network reach the socket at.
    fn host_address(&self) -> Option<SocketAddr> {
        let bound = self.socket.local_addr().ok()?;
        if !bound.ip().is_unspecified() { return Some(bound); }
        // Connecting a UDP socket sends nothing: the system only picks the route and its address.
        let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
        let routed = probe.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).and_then(|()| probe.local_addr()).ok()
            .map(|a| a.ip()).filter(|ip| !ip.is_unspecified() && !ip.is_loopback());
        let ip = routed.or(self.policy.allow_loopback_ice.then_some(IpAddr::V4(Ipv4Addr::LOCALHOST)))?;
        Some(SocketAddr::new(ip, bound.port()))
    }

    /// A candidate with the priority browsers give it.
    fn candidate(&self, kind: CandidateKind, addr: SocketAddr) -> IceCandidate {
        let mut c = IceCandidate::new(kind, addr, if self.hides_addresses() { 30 } else { 32_542 });
        let i = match kind {
            CandidateKind::Host | CandidateKind::Prflx => 0,
            CandidateKind::Srflx => 1,
            // A relay over UDP ranks at type preference 2.
            CandidateKind::Relay => { c.priority |= 2 << 24; 2 }
        };
        c.foundation = self.foundations[i].to_string();
        if kind != CandidateKind::Host { c.related_addr = self.host; }
        c
    }

    fn announce(&mut self, cand: IceCandidate, mdns_name: Option<String>, url: Option<String>, out: &mut VecDeque<TransportEvent>) {
        self.agent.add_local_candidate(cand.clone());
        let Some(c) = filter_local_candidate(&cand, self.privacy, self.has_media_grant, mdns_name, self.policy.allow_loopback_ice) else { return };
        if self.found.iter().any(|f| f.candidate.kind == c.kind && f.candidate.addr == c.addr) { return; }
        let found = LocalCandidate { serial: self.next_found, candidate: c, url };
        self.next_found += 1;
        self.found.push(found.clone());
        // One that comes after the end of the round waits for the next.
        if self.gathering.is_some() || found.candidate.kind == CandidateKind::Host {
            out.push_back(TransportEvent::LocalCandidate(self.round, found));
        }
    }

    /// Asks one server for a candidate.
    fn contact(&mut self, server: IceServer, addr: SocketAddr, stream: Option<TcpStream>, now: u64, out: &mut VecDeque<TransportEvent>) {
        let (scheme, url) = (server.scheme(), server.url);
        if scheme == IceServerScheme::Turn {
            match TurnClient::new(addr, server.username.unwrap_or_default(), server.credential.unwrap_or_default(), self.policy) {
                Ok(mut client) => {
                    if stream.is_some() { client.set_reliable(); }
                    client.allocate(now);
                    let permits = self.remotes.iter().map(|r| (*r, 0)).collect();
                    self.relays.push(Relay { tcp: stream.map(TurnTcp::new), client, url, reported: false, permits, next_permit: 0, held: Vec::new() });
                }
                Err(why) => self.server_failed(url, UNREACHED, why, false, out),
            }
        } else if let Some(g) = &mut self.gathering {
            if g.stun_servers.iter().any(|s| s.addr == addr) { return; }
            if g.stun.add_stun_server(addr) {
                g.stun_servers.push(StunServer { addr, url, answered: false });
            } else {
                self.server_failed(url, UNREACHED, "STUN server address blocked by SSRF policy", false, out);
            }
        }
    }

    /// `asked`: packets went out to it, from an address script may know or not.
    fn server_failed(&self, url: String, code: u16, why: &str, asked: bool, out: &mut VecDeque<TransportEvent>) {
        let local = self.host.filter(|_| asked && !self.hides_addresses());
        out.push_back(TransportEvent::ServerFailed(self.round, ServerFailure { url, code, why: why.into(), local }));
    }

    fn drive_gathering(&mut self, now: u64, out: &mut VecDeque<TransportEvent>) {
        while let Some(rx) = self.gathering.as_ref().and_then(|g| g.resolving.as_ref()) {
            match rx.try_recv() {
                Ok((s, Some((addr, stream)))) => self.contact(s, addr, stream, now, out),
                Ok((s, None)) => self.server_failed(s.url, UNREACHED, "could not resolve or connect to a permitted server address", false, out),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => if let Some(g) = &mut self.gathering { g.resolving = None; },
            }
        }
        let Some(g) = &mut self.gathering else { return };
        let mut asks = Vec::new();
        while let Some(ask) = g.stun.poll_transmit(now) { asks.push(ask); }
        let late = now >= g.deadline;
        let waits = g.resolving.is_some() || g.stun_servers.iter().any(|s| !s.answered)
            || self.relays.iter().any(|r| r.client.state() == TurnState::Allocating);
        for (to, data) in asks { self.send_to(to, &data); }
        let mut failed = Vec::new();
        for r in self.relays.iter_mut().filter(|r| !r.reported) {
            let state = r.client.state();
            if state != TurnState::Failed && !(late && state == TurnState::Allocating) { continue; }
            r.reported = true;
            let (code, why) = r.client.refusal().unwrap_or((UNREACHED, "the TURN server does not answer"));
            failed.push((r.url.clone(), code, why.to_string()));
        }
        if late || !waits {
            let silent = self.gathering.take().into_iter().flat_map(|g| g.stun_servers).filter(|s| !s.answered);
            failed.extend(silent.map(|s| (s.url, UNREACHED, "the STUN server does not answer".to_string())));
        }
        for (url, code, why) in failed { self.server_failed(url, code, &why, true, out); }
        if self.gathering.is_none() { out.push_back(TransportEvent::IceGathering(self.round, IceGatheringState::Complete)); }
    }

    // ----- Remote side -----

    pub fn set_role(&mut self, role: IceRole) {
        if self.agent.state() == IceAgentState::New { self.agent.set_role(role); }
    }

    pub fn restart(&mut self, ufrag: String, pwd: String, now: u64) {
        self.relay_only = self.gathers_relays_only;
        self.before_restart = self.agent.nominated_remote().map(|a| (a, now + RESTART_MS));
        self.local_pwd = pwd.clone();
        self.remote_pwd = None;
        self.agent.restart(ufrag, pwd);
        self.unresolved.clear();
        self.remotes.clear();
        self.remotes_ended = false;
        self.checking_since = None;
        self.by_remote.clear();
        for r in &mut self.relays { r.permits.clear(); }
    }

    pub fn set_remote(&mut self, ufrag: String, pwd: String) {
        self.remote_pwd = Some(pwd.clone());
        self.agent.set_remote_credentials(ufrag, pwd);
    }

    pub fn add_remote(&mut self, mut cand: IceCandidate, now: u64) {
        if let Some(name) = cand.mdns_host.clone() {
            let Some(ip) = self.mdns.lookup(&name) else {
                self.mdns.query_remote(&name);
                self.unresolved.push(Unresolved { name, cand, asked: 1, ask_at: now + 1_000 });
                return;
            };
            cand.addr.set_ip(ip);
        }
        self.pair_remote(cand);
    }

    /// Adds a remote candidate with a known address to the checks.
    fn pair_remote(&mut self, cand: IceCandidate) {
        if cand.addr.is_ipv6() && self.ipv6.is_none() && self.relays.is_empty() { return; }
        let addr = cand.addr;
        if self.agent.add_remote_candidate(cand) && !self.remotes.contains(&addr) {
            self.remotes.push(addr);
            for r in &mut self.relays { r.permits.push((addr, 0)); }
        }
    }

    pub fn end_remote(&mut self) { self.remotes_ended = true; }

    fn drive_names(&mut self, now: u64) {
        let answers = self.mdns.poll();
        let mut resolved = Vec::new();
        let mdns = &mut self.mdns;
        self.unresolved.retain_mut(|u| {
            if let Some((_, ip)) = answers.iter().find(|(name, _)| name.eq_ignore_ascii_case(&u.name)) {
                let mut cand = u.cand.clone();
                cand.addr.set_ip(*ip);
                resolved.push(cand);
                return false;
            }
            if now < u.ask_at { return true; }
            if u.asked >= MDNS_TRIES { return false; }
            mdns.query_remote(&u.name);
            u.ask_at = now + (1_000 << u.asked);
            u.asked += 1;
            true
        });
        for cand in resolved { self.pair_remote(cand); }
        if self.remotes_ended && self.unresolved.is_empty() {
            self.remotes_ended = false;
            self.agent.end_of_remote_candidates();
        }
    }

    // ----- Packets -----

    /// Takes one datagram. What is neither STUN nor TURN comes back, with the peer it is from.
    pub fn receive<'a>(
        &mut self, data: &'a [u8], from: SocketAddr, stream: Option<usize>, now: u64, out: &mut VecDeque<TransportEvent>,
    ) -> Option<(Cow<'a, [u8]>, SocketAddr)> {
        self.bytes_received += data.len() as u64;
        for i in 0..self.relays.len() {
            if self.relays[i].client.server() != from || self.relays[i].tcp.as_ref().map(|_| i) != stream { continue; }
            match self.relays[i].client.receive(data, now) {
                TurnInput::Allocated(addr) => {
                    let (mut cand, url) = (self.candidate(CandidateKind::Relay, addr), self.relays[i].url.clone());
                    cand.related_addr = self.found.iter().map(|f| &f.candidate).find(|c| c.kind == CandidateKind::Srflx).map(|c| c.addr);
                    self.announce(cand, None, Some(url), out);
                    return None;
                }
                TurnInput::PeerData { peer, data } => return self.from_peer(Cow::Owned(data), peer, Path::Relay(i), now),
                TurnInput::Control | TurnInput::ChannelBound { .. } => return None,
                // A STUN answer, when one server does both.
                TurnInput::Ignored => (),
            }
        }
        if stream.is_some() { return None; }
        if let Some(Gathering { stun, stun_servers, .. }) = self.gathering.as_mut().filter(|_| data.first() == Some(&1)) {
            if let Some(server) = stun_servers.iter_mut().find(|s| s.addr == from) {
                stun.receive_stun(data, from, now);
                let (answers, url) = (stun.take_discovered_srflx(), server.url.clone());
                server.answered |= !answers.is_empty();
                for c in answers { self.announce(self.candidate(CandidateKind::Srflx, c.addr), None, Some(url.clone()), out); }
                return None;
            }
        }
        if self.relay_only { return None; }
        self.from_peer(Cow::Borrowed(data), from, Path::Direct, now)
    }

    /// RFC 7983 by first byte: 0..=3 is STUN, 20..=63 DTLS, 128..=191 SRTP and SRTCP.
    fn from_peer<'a>(&mut self, data: Cow<'a, [u8]>, peer: SocketAddr, path: Path, now: u64) -> Option<(Cow<'a, [u8]>, SocketAddr)> {
        match *data.first()? {
            0..=3 => {
                let signed = |pwd: &str| stun::check_integrity(&data, pwd.as_bytes());
                if signed(&self.local_pwd) || self.remote_pwd.as_deref().is_some_and(signed) {
                    if self.heard.len() >= 256 { self.heard.retain(|_, at| now < *at + PATH_LIFE_MS); }
                    self.heard.insert((peer, path), now);
                }
                self.agent.receive_stun(&data, peer, now);
                self.send_checks(Some(path), now);
                None
            }
            20..=63 | 128..=191 => Some((data, peer)),
            _ => None,
        }
    }

    /// Sends what the agent has ready: answers back along the path the request took (`came`),
    /// checks along all of them.
    fn send_checks(&mut self, came: Option<Path>, now: u64) {
        while let Some((to, data)) = self.agent.poll_transmit(now) {
            if let (Some(path), Some(1)) = (came, data.first()) {
                self.send_via(path, to, &data);
                continue;
            }
            self.send_via(Path::Direct, to, &data);
            for i in 0..self.relays.len() {
                if !self.send_via(Path::Relay(i), to, &data) && self.relays[i].permits.iter().any(|(p, _)| *p == to) {
                    self.relays[i].held.push((to, data.clone(), now + 500));
                }
            }
        }
    }

    /// The path in use to `to`.
    fn route(&self, to: SocketAddr, now: u64) -> Path {
        let alive = |path: Path| self.heard.get(&(to, path)).is_some_and(|at| now < *at + PATH_LIFE_MS);
        let relay = (0..self.relays.len()).map(Path::Relay).find(|p| alive(*p));
        if self.relay_only { relay.unwrap_or(Path::Relay(0)) } else if alive(Path::Direct) { Path::Direct } else { relay.unwrap_or(Path::Direct) }
    }

    /// Sends media or data to the peer.
    pub fn send(&mut self, data: &[u8], now: u64) {
        let Some(to) = self.peer(now) else { return };
        if self.send_via(self.route(to, now), to, data) {
            self.traffic.sent(data.len(), now);
            self.record_remote(to, |t| t.sent(data.len(), now));
        }
    }

    /// The one place that writes to the socket. `false` if the path cannot carry it.
    fn send_via(&mut self, path: Path, to: SocketAddr, data: &[u8]) -> bool {
        match path {
            // Going direct would show the peer the address that relay-only keeps from it.
            Path::Direct if self.relay_only => return false,
            Path::Direct => self.send_to(to, data),
            Path::Relay(i) => {
                let Some(client) = self.relays.get_mut(i).map(|r| &mut r.client) else { return false };
                let Some(w) = client.wrap_send(to, data) else { return false };
                self.send_relay(i, &w)
            }
        }
    }

    fn send_relay(&mut self, i: usize, data: &[u8]) -> bool {
        let relay = &mut self.relays[i];
        let Some(tcp) = &mut relay.tcp else {
            let addr = relay.client.server();
            return self.send_to(addr, data);
        };
        match tcp.queue(data) {
            Ok(()) => { self.bytes_sent += data.len() as u64; true }
            Err(err) => {
                if err.kind() != std::io::ErrorKind::WouldBlock { relay.client.transport_failed(); }
                eprintln!("RTC: TURN TCP write failed: {err}");
                false
            }
        }
    }

    fn send_to(&mut self, to: SocketAddr, data: &[u8]) -> bool {
        let socket = if to.is_ipv6() { self.ipv6.as_ref() } else { Some(&self.socket) };
        let sent = is_target_allowed(to, &self.policy) && socket.is_some_and(|s| s.send_to(data, to).is_ok());
        if sent { self.bytes_sent += data.len() as u64; }
        sent
    }

    fn drive_relays(&mut self, now: u64) {
        for i in 0..self.relays.len() {
            let r = &mut self.relays[i];
            if r.client.relayed_addr().is_some() && now >= r.next_permit {
                if let Some((peer, due)) = r.permits.iter_mut().find(|(_, due)| *due <= now) {
                    r.client.create_permission(*peer, now);
                    *due = now + PERMISSION_MS;
                    r.next_permit = now + PERMISSION_PACING_MS;
                }
            }
            for (peer, data, until) in std::mem::take(&mut r.held) {
                if !self.send_via(Path::Relay(i), peer, &data) && now < until { self.relays[i].held.push((peer, data, until)); }
            }
            self.flush_relay(i, now);
        }
    }

    fn flush_relay(&mut self, i: usize, now: u64) {
        let relay = &mut self.relays[i];
        if relay.client.state() == TurnState::Failed { return; }
        if let Some(tcp) = &mut relay.tcp {
            if let Err(err) = tcp.flush() {
                relay.client.transport_failed();
                eprintln!("RTC: TURN TCP flush failed: {err}");
                return;
            }
        }
        while let Some(data) = self.relays[i].client.poll_transmit(now) { self.send_relay(i, &data); }
    }

    /// Gives the allocations back to their servers.
    pub fn release_relays(&mut self, now: u64) {
        for i in 0..self.relays.len() {
            self.relays[i].client.deallocate(now);
            self.flush_relay(i, now);
        }
        self.relays.clear();
    }

    pub fn tick(&mut self, now: u64, out: &mut VecDeque<TransportEvent>) {
        self.drive_names(now);
        self.drive_relays(now);
        self.drive_gathering(now, out);
        self.send_checks(None, now);
        let selected = self.agent.nominated_remote();
        if selected.is_some() && selected != self.selected {
            self.selected = selected;
            self.pair_changes += 1;
        }
        let looking = !self.is_nominated() && matches!(self.agent.state(), IceAgentState::Checking | IceAgentState::Disconnected);
        if looking && now >= *self.checking_since.get_or_insert(now) + CHECKING_MS {
            self.agent.end_of_remote_candidates();
        }
        // Without a relay, relay-only has no way out, and none in.
        if self.relay_only && self.gathering.is_none() && self.relays.iter().all(|r| r.client.relayed_addr().is_none()) { self.agent.give_up(); }
    }
}
