//! TCP and UDP over IPv4 on one Ethernet link, without I/O of its own.
//!
//! Frames come in through `on_rx_frame`; what the stack sends piles up for `take_tx` (and is
//! handed out by `on_rx_frame` and `poll_timers` too). Timers run on the time those two are
//! given. The socket methods mirror the C library's socket calls one to one and never block:
//! they answer `-EAGAIN` or `-EINPROGRESS`, and `wait` sleeps until a socket is ready.
//!
//! - Addresses: everything not this machine's goes to the gateway's MAC (the link has one
//!   router, `NetConfig`); `127.0.0.0/8` and the machine's own address are delivered inside
//!   the stack, never on the wire.
//! - TCP (RFC 9293, without options but MSS): 64 KiB receive and send buffers per
//!   connection, the receive window is the room in the receive buffer (a window update goes
//!   out when 16 KiB came free); segments of at most 1460 bytes; in-order delivery only (a
//!   segment out of order is answered with a duplicate ACK and dropped); retransmission from
//!   the oldest unacknowledged byte after an RTO of 200 ms, doubled up to 4 s, a
//!   connection reset after 8 in a row; fast retransmit after 3 duplicate ACKs; a 1-byte
//!   probe into a closed window. TIME_WAIT lasts 2 s.
//! - UDP: datagrams of up to 1472 bytes, queued per socket up to 256 KiB (a datagram beyond
//!   that is dropped, as a full socket buffer drops it anywhere).
//!
//! All state is in the `NetStack`, behind one lock: the domain that runs the stack hands it to
//! the C library as the `ctx` of every socket call, so no call needs a static.
//!
//! Cost: a frame in or a socket call is one lock and work linear in the bytes moved and the
//! number of sockets (a socket is found by a scan).

use crate::wireguard::{WgAction, WgConfig, WireGuardDevice, WG_MTU};
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The text a connection to the banner port gets: what a live patch of this file changes.
#[inline(never)]
pub fn banner() -> &'static str {
    "makepad-net v1"
}

/// The machine's place on its link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetConfig {
    pub local_mac: [u8; 6],
    pub local_ip: [u8; 4],    // [10, 0, 2, 15]
    pub gateway_mac: [u8; 6], // [0x52, 0x54, 0x00, 0x12, 0x34, 0x02]
    pub gateway_ip: [u8; 4],  // [10, 0, 2, 2]
    pub subnet_mask: [u8; 4], // [255, 255, 255, 0]
    pub dns_servers: [[u8; 4]; 2],
    pub ntp_servers: [[u8; 4]; 2],
}

impl NetConfig {
    pub const fn static_ipv4(
        local_mac: [u8; 6],
        local_ip: [u8; 4],
        gateway_mac: [u8; 6],
        gateway_ip: [u8; 4],
    ) -> Self {
        Self {
            local_mac,
            local_ip,
            gateway_mac,
            gateway_ip,
            subnet_mask: [255, 255, 255, 0],
            dns_servers: [[1, 1, 1, 1], [9, 9, 9, 9]],
            ntp_servers: [[0; 4]; 2],
        }
    }
}

// errno values (Linux), as the socket calls return them, negated.
pub const EBADF: i32 = 9;
pub const EAGAIN: i32 = 11;
pub const EINVAL: i32 = 22;
pub const EPIPE: i32 = 32;
pub const EDESTADDRREQ: i32 = 89;
pub const EMSGSIZE: i32 = 90;
pub const EPROTONOSUPPORT: i32 = 93;
pub const EOPNOTSUPP: i32 = 95;
pub const EAFNOSUPPORT: i32 = 97;
pub const EADDRINUSE: i32 = 98;
pub const EADDRNOTAVAIL: i32 = 99;
pub const ECONNRESET: i32 = 104;
pub const EISCONN: i32 = 106;
pub const ENOTCONN: i32 = 107;
pub const ETIMEDOUT: i32 = 110;
pub const ECONNREFUSED: i32 = 111;
pub const EALREADY: i32 = 114;
pub const EINPROGRESS: i32 = 115;

pub const POLLIN: i16 = 1;
pub const POLLOUT: i16 = 4;
pub const POLLERR: i16 = 8;
pub const POLLHUP: i16 = 0x10;

/// `set_opt`: takes the pending error (`SO_ERROR`).
pub const OPT_TAKE_ERROR: u32 = 0x100;
/// `set_opt`: `SO_REUSEADDR`.
pub const OPT_REUSEADDR: u32 = 0x101;
/// `set_opt`: `SO_BROADCAST`.
pub const OPT_BROADCAST: u32 = 0x102;
/// `set_opt`: `IP_ADD_MEMBERSHIP` (`val` = IPv4 group as native `u32`).
pub const OPT_ADD_MEMBERSHIP: u32 = 0x103;
pub const MSG_PEEK: i32 = 2;

const AF_INET: i32 = 2;
const SOCK_STREAM: i32 = 1;
const SOCK_DGRAM: i32 = 2;
const IP_PROTO_TCP: u8 = 6;
const IP_PROTO_UDP: u8 = 17;
const TCP_FIN: u8 = 0x01;
const TCP_SYN: u8 = 0x02;
const TCP_RST: u8 = 0x04;
const TCP_PSH: u8 = 0x08;
const TCP_ACK: u8 = 0x10;

/// The largest TCP payload of one segment on this link (1500 - 20 - 20).
pub const MSS: usize = 1460;
/// The receive buffer: the largest window a 16-bit field without scaling advertises.
const RX_CAP: usize = 65535;
const TX_CAP: usize = 64 << 10;
const WINDOW_UPDATE: usize = 16 << 10;
const RTO_MIN_MS: u64 = 200;
const RTO_MAX_MS: u64 = 4000;
const MAX_RETRIES: u32 = 8;
const TIME_WAIT_MS: u64 = 2000;
/// How long an orphaned connection waits in FIN_WAIT_2 for the peer's FIN.
const FIN_WAIT2_MS: u64 = 30_000;
const UDP_MAX_PAYLOAD: usize = 1472;
const UDP_QUEUE_BYTES: usize = 256 << 10;
const EPHEMERAL_FIRST: u16 = 49152;

type Addr = ([u8; 4], u16);

fn ip_be(ip: [u8; 4]) -> u32 {
    u32::from_ne_bytes(ip)
}

fn ip_of(ip_be: u32) -> [u8; 4] {
    ip_be.to_ne_bytes()
}

fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

fn seq_le(a: u32, b: u32) -> bool {
    !seq_lt(b, a)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TcpState {
    Closed,
    Listen,
    SynSent,
    SynRcvd,
    Established,
    FinWait1,
    FinWait2,
    CloseWait,
    Closing,
    LastAck,
    TimeWait,
}

struct Tcp {
    state: TcpState,
    remote: Addr,
    iss: u32,
    snd_una: u32,
    snd_nxt: u32,
    snd_wnd: u32,
    peer_mss: usize,
    /// The bytes from `snd_una` on: sent and unacknowledged, then not yet sent.
    tx: VecDeque<u8>,
    /// The user wrote its last byte (shutdown or close): a FIN follows the data.
    fin_queued: bool,
    fin_sent: bool,
    rcv_nxt: u32,
    rx: VecDeque<u8>,
    /// The peer's FIN came: after `rx`, the stream ends.
    rx_closed: bool,
    read_shutdown: bool,
    /// The window last advertised.
    adv_wnd: usize,
    rto: u64,
    deadline: Option<u64>,
    retries: u32,
    dup_acks: u32,
    /// The connection ended by a reset or a timeout: no more data either way.
    dead: bool,
    /// Listening: the backlog, the connections ready for `accept`.
    backlog: usize,
    accept_q: VecDeque<u32>,
    /// A connection made by a listener and not yet accepted.
    parent: Option<u32>,
}

impl Tcp {
    fn new() -> Tcp {
        Tcp {
            state: TcpState::Closed,
            remote: ([0; 4], 0),
            iss: 0,
            snd_una: 0,
            snd_nxt: 0,
            snd_wnd: 0,
            peer_mss: 536,
            tx: VecDeque::new(),
            fin_queued: false,
            fin_sent: false,
            rcv_nxt: 0,
            rx: VecDeque::new(),
            rx_closed: false,
            read_shutdown: false,
            adv_wnd: RX_CAP,
            rto: RTO_MIN_MS,
            deadline: None,
            retries: 0,
            dup_acks: 0,
            dead: false,
            backlog: 0,
            accept_q: VecDeque::new(),
            parent: None,
        }
    }

    fn window(&self) -> usize {
        RX_CAP - self.rx.len()
    }

    /// Whether this side may still send segments of the connection.
    fn synchronized(&self) -> bool {
        matches!(self.state, TcpState::Established | TcpState::CloseWait | TcpState::FinWait1 | TcpState::FinWait2 | TcpState::Closing | TcpState::LastAck)
    }

    /// Data bytes already sent (the FIN, when sent, is the last sequence number in flight).
    fn sent_data(&self) -> usize {
        (self.snd_nxt.wrapping_sub(self.snd_una) as usize).saturating_sub(usize::from(self.fin_sent && self.state != TcpState::SynSent && self.state != TcpState::SynRcvd))
    }
}

struct Udp {
    remote: Option<Addr>,
    queue: VecDeque<(Addr, Vec<u8>)>,
    queued: usize,
    broadcast: bool,
    multicast_groups: Vec<[u8; 4]>,
}

enum Kind {
    Tcp(Box<Tcp>),
    Udp(Udp),
}

struct Sock {
    kind: Kind,
    local: Addr,
    bound: bool,
    reuse: bool,
    /// The C library still has a descriptor for it; when not, the socket goes once its
    /// connection has ended.
    user_open: bool,
    /// The pending error (`SO_ERROR`), as a positive errno.
    error: i32,
}

impl Sock {
    fn tcp(&self) -> Option<&Tcp> {
        match &self.kind {
            Kind::Tcp(t) => Some(t),
            Kind::Udp(_) => None,
        }
    }
    fn tcp_mut(&mut self) -> Option<&mut Tcp> {
        match &mut self.kind {
            Kind::Tcp(t) => Some(t),
            Kind::Udp(_) => None,
        }
    }
    fn is_tcp(&self) -> bool {
        matches!(self.kind, Kind::Tcp(_))
    }
}

const ARP_CAP: usize = 64;
const ARP_TTL_MS: u64 = 300_000;
const ARP_PENDING_CAP: usize = 16;

#[derive(Clone, Copy)]
struct ArpEntry {
    ip: [u8; 4],
    mac: [u8; 6],
    expires_ms: u64, // u64::MAX for pre-seeded gateway entry
}

struct ArpTable {
    entries: Vec<ArpEntry>,
    pending: VecDeque<([u8; 4], Vec<u8>)>,
}

impl ArpTable {
    fn new(cfg: &NetConfig) -> Self {
        let mut t = Self { entries: Vec::new(), pending: VecDeque::new() };
        if cfg.gateway_ip != [0; 4] && cfg.gateway_mac != [0; 6] {
            t.entries.push(ArpEntry { ip: cfg.gateway_ip, mac: cfg.gateway_mac, expires_ms: u64::MAX });
        }
        t
    }

    fn lookup(&self, ip: [u8; 4], now_ms: u64) -> Option<[u8; 6]> {
        self.entries
            .iter()
            .find(|e| e.ip == ip && e.expires_ms > now_ms)
            .map(|e| e.mac)
    }

    fn learn(&mut self, ip: [u8; 4], mac: [u8; 6], now_ms: u64) {
        if ip == [0; 4] || mac == [0; 6] || (mac[0] & 1) != 0 {
            return;
        }
        let exp = now_ms.saturating_add(ARP_TTL_MS);
        if let Some(e) = self.entries.iter_mut().find(|e| e.ip == ip) {
            e.mac = mac;
            e.expires_ms = exp;
            return;
        }
        if self.entries.len() >= ARP_CAP {
            if let Some((idx, _)) = self.entries.iter().enumerate().min_by_key(|(_, e)| e.expires_ms) {
                self.entries.swap_remove(idx);
            }
        }
        self.entries.push(ArpEntry { ip, mac, expires_ms: exp });
    }

    fn queue_pending(&mut self, next_hop: [u8; 4], ipv4_pkt: Vec<u8>) {
        if self.pending.len() >= ARP_PENDING_CAP {
            self.pending.pop_front();
        }
        self.pending.push_back((next_hop, ipv4_pkt));
    }

    fn take_pending(&mut self, ip: [u8; 4]) -> Vec<Vec<u8>> {
        let mut ready = Vec::new();
        let mut i = 0;
        while i < self.pending.len() {
            if self.pending[i].0 == ip {
                ready.push(self.pending.remove(i).unwrap().1);
            } else {
                i += 1;
            }
        }
        ready
    }
}

struct Inner {
    cfg: NetConfig,
    arp: ArpTable,
    wg: Option<WireGuardDevice>,
    wg_rand_counter: u64,
    socks: Vec<Option<Sock>>,
    next_port: u16,
    isn_counter: u64,
    seed: [u8; 32],
    ident: u16,
    /// Frames for the wire.
    tx: Vec<Vec<u8>>,
    /// Frames to this machine, processed before a call returns.
    loopback: VecDeque<Vec<u8>>,
    /// The time the stack last saw (ms): what timers that socket calls start count from.
    now: u64,
    /// Datagrams dropped for a full socket queue, frames dropped for errors.
    pub udp_dropped: u64,
}

/// The network stack. Shared by every thread that makes socket calls and the one that feeds
/// it frames and timer ticks.
pub struct NetStack {
    inner: Mutex<Inner>,
    changed: Condvar,
}

impl NetStack {
    pub fn new(cfg: NetConfig, seed: [u8; 32]) -> Self {
        let arp = ArpTable::new(&cfg);
        NetStack {
            inner: Mutex::new(Inner {
                cfg,
                arp,
                wg: None,
                wg_rand_counter: 0,
                socks: Vec::new(),
                next_port: EPHEMERAL_FIRST,
                isn_counter: 0,
                seed,
                ident: 1,
                tx: Vec::new(),
                loopback: VecDeque::new(),
                now: 0,
                udp_dropped: 0,
            }),
            changed: Condvar::new(),
        }
    }

    pub fn config(&self) -> NetConfig {
        self.lock().cfg
    }

    /// Dynamically updates link L2/L3 identity (e.g. after DHCP lease bind or renewal).
    pub fn reconfigure(&self, cfg: NetConfig) {
        let mut inner = self.lock();
        inner.cfg = cfg;
        if cfg.gateway_ip != [0; 4] && cfg.gateway_mac != [0; 6] {
            let now = inner.now;
            inner.arp.learn(cfg.gateway_ip, cfg.gateway_mac, now);
        }
        drop(inner);
        self.changed.notify_all();
    }

    /// Attaches a WireGuard tunnel interface to this stack.
    pub fn install_wireguard(&self, cfg: WgConfig) {
        let mut inner = self.lock();
        inner.wg = Some(WireGuardDevice::new(cfg));
        drop(inner);
        self.changed.notify_all();
    }

    /// Removes the attached WireGuard tunnel interface.
    pub fn remove_wireguard(&self) {
        let mut inner = self.lock();
        inner.wg = None;
        drop(inner);
        self.changed.notify_all();
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Ends a call that changed state: frames to this machine are processed, and every
    /// waiter looks again.
    fn done<T>(&self, mut inner: MutexGuard<'_, Inner>, result: T) -> T {
        inner.run_loopback();
        drop(inner);
        self.changed.notify_all();
        result
    }

    /// Feeds one Ethernet frame from the wire; the frames to send go to `tx_out`.
    pub fn on_rx_frame(&self, frame: &[u8], now_ms: u64, tx_out: &mut Vec<Vec<u8>>) {
        let mut inner = self.lock();
        inner.now = inner.now.max(now_ms);
        inner.input(frame);
        inner.run_loopback();
        tx_out.append(&mut inner.tx);
        drop(inner);
        self.changed.notify_all();
    }

    /// Runs the timers due at `now_ms` (retransmissions, TIME_WAIT, WireGuard); the frames to send go
    /// to `tx_out`. Returns the milliseconds until the next timer (1000 when none runs).
    pub fn poll_timers(&self, now_ms: u64, tx_out: &mut Vec<Vec<u8>>) -> u64 {
        let mut inner = self.lock();
        inner.now = inner.now.max(now_ms);
        let next = inner.timers();
        inner.run_loopback();
        tx_out.append(&mut inner.tx);
        drop(inner);
        self.changed.notify_all();
        next.map_or(1000, |at| at.saturating_sub(now_ms))
    }

    /// The frames socket calls queued for the wire.
    pub fn take_tx(&self, out: &mut Vec<Vec<u8>>) {
        out.append(&mut self.lock().tx);
    }

    // --- the socket calls ----------------------------------------------------------------------

    #[inline(never)]
    pub fn open(&self, domain: i32, kind: i32, proto: i32) -> i32 {
        if domain != AF_INET {
            return -EAFNOSUPPORT;
        }
        let kind = match (kind, proto) {
            (SOCK_STREAM, 0 | 6) => Kind::Tcp(Box::new(Tcp::new())),
            (SOCK_DGRAM, 0 | 17) => Kind::Udp(Udp { remote: None, queue: VecDeque::new(), queued: 0, broadcast: false, multicast_groups: Vec::new() }),
            (SOCK_STREAM | SOCK_DGRAM, _) => return -EPROTONOSUPPORT,
            _ => return -EINVAL,
        };
        let mut inner = self.lock();
        let sock = Sock { kind, local: ([0; 4], 0), bound: false, reuse: false, user_open: true, error: 0 };
        let id = match inner.socks.iter().position(Option::is_none) {
            Some(free) => {
                inner.socks[free] = Some(sock);
                free
            }
            None => {
                inner.socks.push(Some(sock));
                inner.socks.len() - 1
            }
        };
        id as i32
    }

    #[inline(never)]
    pub fn bind(&self, id: u32, ip_be: u32, port: u16) -> i32 {
        let mut inner = self.lock();
        let ip = ip_of(ip_be);
        let wg_ip = inner.wg.as_ref().map(|w| w.tunnel_ip);
        if ip != [0; 4] && ip != inner.cfg.local_ip && ip[0] != 127 && wg_ip != Some(ip) {
            return -EADDRNOTAVAIL;
        }
        let Some(sock) = inner.sock(id) else { return -EBADF };
        if sock.bound {
            return -EINVAL;
        }
        let (tcp, reuse) = (sock.is_tcp(), sock.reuse);
        let port = if port == 0 {
            match inner.ephemeral_port(tcp) {
                Some(port) => port,
                None => return -EADDRINUSE,
            }
        } else {
            if inner.port_conflict(id, tcp, ip, port, reuse) {
                return -EADDRINUSE;
            }
            port
        };
        let sock = inner.sock_mut(id).unwrap();
        sock.local = (ip, port);
        sock.bound = true;
        0
    }

    #[inline(never)]
    pub fn listen(&self, id: u32, backlog: i32) -> i32 {
        let mut inner = self.lock();
        let Some(sock) = inner.sock(id) else { return -EBADF };
        if !sock.is_tcp() {
            return -EOPNOTSUPP;
        }
        if !sock.bound {
            let Some(port) = inner.ephemeral_port(true) else { return -EADDRINUSE };
            let sock = inner.sock_mut(id).unwrap();
            sock.local = ([0; 4], port);
            sock.bound = true;
        }
        let tcp = inner.sock_mut(id).unwrap().tcp_mut().unwrap();
        match tcp.state {
            TcpState::Closed | TcpState::Listen => {
                tcp.state = TcpState::Listen;
                tcp.backlog = backlog.max(1) as usize;
                0
            }
            _ => -EINVAL,
        }
    }

    /// A connection that completed its handshake: its id, the peer in `out`.
    #[inline(never)]
    pub fn accept(&self, id: u32, out: &mut (u32, u16)) -> i32 {
        let mut inner = self.lock();
        let Some(tcp) = inner.sock_mut(id).and_then(Sock::tcp_mut) else { return -EBADF };
        if tcp.state != TcpState::Listen {
            return -EINVAL;
        }
        let Some(child) = tcp.accept_q.pop_front() else { return -EAGAIN };
        let sock = inner.sock_mut(child).expect("a queued connection exists");
        sock.user_open = true;
        let tcp = sock.tcp_mut().unwrap();
        tcp.parent = None;
        *out = (ip_be(tcp.remote.0), tcp.remote.1);
        child as i32
    }

    /// Starts a connection: 0 when it is made already (this machine), `-EINPROGRESS` while
    /// the handshake runs.
    #[inline(never)]
    pub fn connect(&self, id: u32, ip_be_: u32, port: u16) -> i32 {
        let mut inner = self.lock();
        let remote = (ip_of(ip_be_), port);
        if port == 0 || remote.0 == [0; 4] {
            return -EINVAL;
        }
        let Some(sock) = inner.sock(id) else { return -EBADF };
        if let Kind::Udp(_) = sock.kind {
            if !sock.bound {
                let Some(port) = inner.ephemeral_port(false) else { return -EADDRINUSE };
                inner.sock_mut(id).unwrap().local = ([0; 4], port);
                inner.sock_mut(id).unwrap().bound = true;
            }
            if let Kind::Udp(udp) = &mut inner.sock_mut(id).unwrap().kind {
                udp.remote = Some(remote);
            }
            return 0;
        }
        match sock.tcp().unwrap().state {
            TcpState::Closed if !sock.tcp().unwrap().dead => {}
            TcpState::SynSent => return -EALREADY,
            TcpState::Listen | TcpState::Closed => return -EINVAL,
            _ => return -EISCONN,
        }
        let local_ip = inner.source_ip(remote.0, inner.sock(id).unwrap().local.0);
        let mss_for_dst = inner.mss_for_dst(remote.0);
        if !inner.sock(id).unwrap().bound {
            let Some(port) = inner.ephemeral_port(true) else { return -EADDRINUSE };
            let sock = inner.sock_mut(id).unwrap();
            sock.local.1 = port;
            sock.bound = true;
        }
        let iss = inner.isn();
        let now = inner.now;
        let sock = inner.sock_mut(id).unwrap();
        sock.local.0 = local_ip;
        let local = sock.local;
        let tcp = sock.tcp_mut().unwrap();
        tcp.state = TcpState::SynSent;
        tcp.remote = remote;
        tcp.iss = iss;
        tcp.snd_una = iss;
        tcp.snd_nxt = iss.wrapping_add(1);
        tcp.rto = RTO_MIN_MS;
        tcp.deadline = Some(now + RTO_MIN_MS);
        let window = tcp.window() as u16;
        tcp.adv_wnd = tcp.window();
        inner.segment(local, remote, iss, 0, TCP_SYN, window, Some(mss_for_dst as u16), &[]);
        inner.run_loopback();
        let result = match inner.sock(id) {
            Some(sock) if sock.tcp().is_some_and(|t| t.state == TcpState::Established) => 0,
            Some(sock) if sock.error != 0 => {
                let e = sock.error;
                inner.sock_mut(id).unwrap().error = 0;
                -e
            }
            _ => -EINPROGRESS,
        };
        self.done(inner, result)
    }

    /// Sends `data` (to `dst` for an unconnected datagram socket). The bytes taken, or
    /// `-EAGAIN` when the send buffer is full.
    #[inline(never)]
    pub fn send(&self, id: u32, data: &[u8], dst: Option<(u32, u16)>) -> isize {
        let mut inner = self.lock();
        let Some(sock) = inner.sock(id) else { return -EBADF as isize };
        if !sock.is_tcp() {
            let result = inner.send_datagram(id, data, dst.filter(|d| d.1 != 0).map(|(ip, port)| (ip_of(ip), port)));
            return self.done(inner, result);
        }
        let error = sock.error;
        let tcp = sock.tcp().unwrap();
        match tcp.state {
            _ if tcp.dead => {
                inner.sock_mut(id).unwrap().error = 0;
                return -(if error != 0 { error } else { EPIPE }) as isize;
            }
            TcpState::SynSent | TcpState::SynRcvd => return -EAGAIN as isize,
            TcpState::Established | TcpState::CloseWait if !tcp.fin_queued => {}
            TcpState::Closed | TcpState::Listen => return -ENOTCONN as isize,
            _ => return -EPIPE as isize,
        }
        let tcp = inner.sock_mut(id).unwrap().tcp_mut().unwrap();
        let n = data.len().min(TX_CAP - tcp.tx.len());
        if n == 0 {
            return if data.is_empty() { 0 } else { -EAGAIN as isize };
        }
        tcp.tx.extend(&data[..n]);
        inner.output(id, false);
        self.done(inner, n as isize)
    }

    /// Receives into `out`: the bytes read, 0 at the end of the stream, `-EAGAIN` when
    /// nothing is there yet. `from`: the sender (a datagram's, or the connection's peer).
    #[inline(never)]
    pub fn recv(&self, id: u32, out: &mut [u8], flags: i32, from: &mut (u32, u16)) -> isize {
        let mut inner = self.lock();
        let Some(sock) = inner.sock_mut(id) else { return -EBADF as isize };
        if let Kind::Udp(udp) = &mut sock.kind {
            let Some((addr, datagram)) = (if flags & MSG_PEEK != 0 { udp.queue.front().cloned() } else { udp.queue.pop_front() }) else { return -EAGAIN as isize };
            if flags & MSG_PEEK == 0 {
                udp.queued -= datagram.len();
            }
            let n = out.len().min(datagram.len());
            out[..n].copy_from_slice(&datagram[..n]);
            *from = (ip_be(addr.0), addr.1);
            return n as isize;
        }
        let error = sock.error;
        let tcp = sock.tcp_mut().unwrap();
        *from = (ip_be(tcp.remote.0), tcp.remote.1);
        if tcp.rx.is_empty() || out.is_empty() {
            if tcp.read_shutdown || tcp.rx_closed {
                return 0;
            }
            if tcp.dead {
                sock.error = 0;
                return if error != 0 { -error as isize } else { 0 };
            }
            return match tcp.state {
                TcpState::Closed | TcpState::Listen => -ENOTCONN as isize,
                _ if out.is_empty() => 0,
                _ => -EAGAIN as isize,
            };
        }
        let n = out.len().min(tcp.rx.len());
        for (o, b) in out.iter_mut().zip(tcp.rx.iter()) {
            *o = *b;
        }
        if flags & MSG_PEEK != 0 {
            return n as isize;
        }
        tcp.rx.drain(..n);
        // A window update once enough came free that the peer should hear of it.
        let window = tcp.window();
        if tcp.synchronized() && (window >= tcp.adv_wnd + WINDOW_UPDATE.min(RX_CAP / 2) || (tcp.adv_wnd < MSS && window >= MSS)) {
            inner.ack(id);
        }
        self.done(inner, n as isize)
    }

    /// `how`: 0 no more reading, 1 no more writing (a FIN goes out after the data), 2 both.
    #[inline(never)]
    pub fn shutdown(&self, id: u32, how: i32) -> i32 {
        let mut inner = self.lock();
        let Some(tcp) = inner.sock_mut(id).and_then(Sock::tcp_mut) else { return -ENOTCONN };
        if !matches!(how, 0..=2) {
            return -EINVAL;
        }
        if matches!(tcp.state, TcpState::Closed | TcpState::Listen | TcpState::SynSent) && !tcp.dead {
            return -ENOTCONN;
        }
        if how != 1 {
            tcp.read_shutdown = true;
        }
        if how != 0 && !tcp.fin_queued {
            tcp.fin_queued = true;
            inner.output(id, false);
        }
        self.done(inner, 0)
    }

    /// The C library let go of the socket. A connection closes in the background: its data
    /// and FIN still go out (unless data came in that nobody read: then it is reset).
    #[inline(never)]
    pub fn close(&self, id: u32) -> i32 {
        let mut inner = self.lock();
        let Some(sock) = inner.sock_mut(id) else { return -EBADF };
        sock.user_open = false;
        let Some(tcp) = sock.tcp_mut() else {
            inner.socks[id as usize] = None;
            return self.done(inner, 0);
        };
        match tcp.state {
            TcpState::Listen => {
                // Connections nobody accepted are reset.
                let children: Vec<u32> = inner.children_of(id);
                for child in children {
                    inner.reset(child, 0);
                    inner.socks[child as usize] = None;
                }
                inner.socks[id as usize] = None;
            }
            TcpState::Closed | TcpState::SynSent | TcpState::TimeWait => inner.socks[id as usize] = None,
            _ if tcp.dead => inner.socks[id as usize] = None,
            _ if !tcp.rx.is_empty() => {
                inner.reset(id, 0);
                inner.socks[id as usize] = None;
            }
            _ => {
                if !tcp.fin_queued {
                    tcp.fin_queued = true;
                    inner.output(id, false);
                }
            }
        }
        self.done(inner, 0)
    }

    /// What the socket is ready for, of `want` plus `POLLERR` and `POLLHUP`.
    #[inline(never)]
    pub fn poll_events(&self, id: u32, want: i16) -> i16 {
        self.lock().events(id) & (want | POLLERR | POLLHUP)
    }

    /// Sleeps until `poll_events(id, want)` is not 0, or `timeout_ms` passed (-1: no end).
    #[inline(never)]
    pub fn wait(&self, id: u32, want: i16, timeout_ms: i32) -> i16 {
        let deadline = (timeout_ms >= 0).then(|| std::time::Instant::now() + Duration::from_millis(timeout_ms as u64));
        let mut inner = self.lock();
        loop {
            let ready = inner.events(id) & (want | POLLERR | POLLHUP);
            if ready != 0 {
                return ready;
            }
            inner = match deadline {
                None => self.changed.wait(inner).unwrap_or_else(|e| e.into_inner()),
                Some(deadline) => {
                    let now = std::time::Instant::now();
                    if now >= deadline {
                        return 0;
                    }
                    self.changed.wait_timeout(inner, deadline - now).unwrap_or_else(|e| e.into_inner()).0
                }
            };
        }
    }

    /// `OPT_TAKE_ERROR`, `OPT_REUSEADDR`, `OPT_BROADCAST`, `OPT_ADD_MEMBERSHIP`.
    #[inline(never)]
    pub fn set_opt(&self, id: u32, opt: u32, val: i64) -> i32 {
        let mut inner = self.lock();
        let Some(sock) = inner.sock_mut(id) else { return -EBADF };
        match opt {
            OPT_TAKE_ERROR => std::mem::take(&mut sock.error),
            OPT_REUSEADDR => {
                sock.reuse = val != 0;
                0
            }
            OPT_BROADCAST => {
                if let Kind::Udp(u) = &mut sock.kind {
                    u.broadcast = val != 0;
                }
                0
            }
            OPT_ADD_MEMBERSHIP => {
                if let Kind::Udp(u) = &mut sock.kind {
                    let group = ip_of(val as u32);
                    if !u.multicast_groups.contains(&group) {
                        u.multicast_groups.push(group);
                    }
                }
                0
            }
            _ => 0,
        }
    }

    /// The socket's own address (`peer` 0) or its peer's (`peer` 1, `-ENOTCONN` without one).
    #[inline(never)]
    pub fn get_addr(&self, id: u32, peer: u32, out: &mut (u32, u16)) -> i32 {
        let inner = self.lock();
        let Some(sock) = inner.sock(id) else { return -EBADF };
        let addr = if peer == 0 {
            Some(sock.local)
        } else {
            match &sock.kind {
                Kind::Tcp(t) if !matches!(t.state, TcpState::Closed | TcpState::Listen) => Some(t.remote),
                Kind::Udp(u) => u.remote,
                _ => None,
            }
        };
        match addr {
            Some((ip, port)) => {
                *out = (ip_be(ip), port);
                0
            }
            None => -ENOTCONN,
        }
    }

    /// Sockets the stack still keeps (connections closing in the background included).
    pub fn socket_count(&self) -> usize {
        self.lock().socks.iter().filter(|s| s.is_some()).count()
    }
}

impl Inner {
    fn sock(&self, id: u32) -> Option<&Sock> {
        self.socks.get(id as usize)?.as_ref()
    }

    fn sock_mut(&mut self, id: u32) -> Option<&mut Sock> {
        self.socks.get_mut(id as usize)?.as_mut()
    }

    fn children_of(&self, parent: u32) -> Vec<u32> {
        (0..self.socks.len() as u32).filter(|&i| self.sock(i).and_then(Sock::tcp).is_some_and(|t| t.parent == Some(parent))).collect()
    }

    fn port_conflict(&self, me: u32, tcp: bool, ip: [u8; 4], port: u16, reuse: bool) -> bool {
        self.socks.iter().enumerate().filter(|(i, _)| *i as u32 != me).filter_map(|(_, s)| s.as_ref()).any(|s| {
            let overlaps = s.local.1 == port && (s.local.0 == ip || s.local.0 == [0; 4] || ip == [0; 4]);
            let listening = s.tcp().is_some_and(|t| t.state == TcpState::Listen);
            overlaps && s.is_tcp() == tcp && (s.bound || listening) && (!tcp || !reuse || listening || (s.user_open && s.tcp().is_some_and(|t| t.parent.is_none() && t.state == TcpState::Closed)))
        })
    }

    fn ephemeral_port(&mut self, tcp: bool) -> Option<u16> {
        for _ in 0..(u16::MAX - EPHEMERAL_FIRST + 1) {
            let port = self.next_port;
            self.next_port = if port == u16::MAX { EPHEMERAL_FIRST } else { port + 1 };
            if !self.socks.iter().flatten().any(|s| s.is_tcp() == tcp && s.local.1 == port) {
                return Some(port);
            }
        }
        None
    }

    fn isn(&mut self) -> u32 {
        self.isn_counter += 1;
        let digest = crate::crypto::sha256(&[&self.seed[..], &self.isn_counter.to_le_bytes(), &self.now.to_le_bytes()].concat());
        u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]])
    }

    fn is_local(&self, ip: [u8; 4]) -> bool {
        ip[0] == 127
            || (self.cfg.local_ip != [0; 4] && ip == self.cfg.local_ip)
            || self.wg.as_ref().is_some_and(|w| ip == w.tunnel_ip)
    }

    fn is_subnet_broadcast(&self, dst: [u8; 4]) -> bool {
        if dst == [255; 4] {
            return true;
        }
        let m = u32::from_be_bytes(self.cfg.subnet_mask);
        let l = u32::from_be_bytes(self.cfg.local_ip);
        let d = u32::from_be_bytes(dst);
        m != 0 && m != u32::MAX && l != 0 && (d & m) == (l & m) && (d | m) == u32::MAX
    }

    fn is_on_link(&self, dst: [u8; 4]) -> bool {
        let m = u32::from_be_bytes(self.cfg.subnet_mask);
        let l = u32::from_be_bytes(self.cfg.local_ip);
        let d = u32::from_be_bytes(dst);
        m != 0 && l != 0 && (d & m) == (l & m)
    }

    fn mss_for_dst(&self, dst: [u8; 4]) -> usize {
        if self.wg.as_ref().is_some_and(|w| w.matches_route(dst)) {
            WG_MTU - 40
        } else {
            MSS
        }
    }

    fn wg_rand64(&mut self) -> [u8; 64] {
        self.wg_rand_counter = self.wg_rand_counter.wrapping_add(1);
        let a = crate::crypto::sha256(&[&self.seed[..], &self.wg_rand_counter.to_le_bytes(), &self.now.to_le_bytes(), b"wg0"].concat());
        let b = crate::crypto::sha256(&[&self.seed[..], &self.wg_rand_counter.to_le_bytes(), &self.now.to_le_bytes(), b"wg1"].concat());
        let mut out = [0u8; 64];
        out[..32].copy_from_slice(&a);
        out[32..].copy_from_slice(&b);
        out
    }

    fn current_utc_ns() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs().saturating_mul(1_000_000_000).saturating_add(u64::from(d.subsec_nanos())))
            .unwrap_or(0)
    }

    /// The source address for a connection to `remote` from a socket bound to `bound`.
    fn source_ip(&self, remote: [u8; 4], bound: [u8; 4]) -> [u8; 4] {
        if bound != [0; 4] {
            bound
        } else if remote[0] == 127 {
            [127, 0, 0, 1]
        } else if !self.is_subnet_broadcast(remote) && (remote[0] & 0xF0) != 0xE0 {
            if let Some(wg) = self.wg.as_ref().filter(|w| w.matches_route(remote)) {
                wg.tunnel_ip
            } else {
                self.cfg.local_ip
            }
        } else {
            self.cfg.local_ip
        }
    }

    // --- frames out ----------------------------------------------------------------------------

    fn emit_eth_ipv4(&mut self, dst_mac: [u8; 6], ipv4: &[u8]) {
        let mut f = Vec::with_capacity(14 + ipv4.len());
        f.extend_from_slice(&dst_mac);
        f.extend_from_slice(&self.cfg.local_mac);
        f.extend_from_slice(&[0x08, 0x00]);
        f.extend_from_slice(ipv4);
        self.tx.push(f);
    }

    fn emit_arp(&mut self, op: u16, target_mac: [u8; 6], target_ip: [u8; 4]) {
        let mut f = Vec::with_capacity(60);
        f.extend_from_slice(if op == 1 { &[0xFF; 6] } else { &target_mac });
        f.extend_from_slice(&self.cfg.local_mac);
        f.extend_from_slice(&[0x08, 0x06]);
        f.extend_from_slice(&[0, 1, 8, 0, 6, 4]);
        f.extend_from_slice(&op.to_be_bytes());
        f.extend_from_slice(&self.cfg.local_mac);
        f.extend_from_slice(&self.cfg.local_ip);
        f.extend_from_slice(if op == 1 { &[0; 6] } else { &target_mac });
        f.extend_from_slice(&target_ip);
        f.resize(60, 0);
        self.tx.push(f);
    }

    fn handle_wg_actions(&mut self, actions: Vec<WgAction>, wg_port: u16) {
        for act in actions {
            match act {
                WgAction::SendUdp { dst_ip, dst_port, payload } => {
                    let src = self.cfg.local_ip;
                    let mut u = Vec::with_capacity(8 + payload.len());
                    u.extend_from_slice(&wg_port.to_be_bytes());
                    u.extend_from_slice(&dst_port.to_be_bytes());
                    u.extend_from_slice(&((8 + payload.len()) as u16).to_be_bytes());
                    u.extend_from_slice(&[0, 0]);
                    u.extend_from_slice(&payload);
                    let sum = match l4_checksum(src, dst_ip, IP_PROTO_UDP, &u) {
                        0 => 0xFFFF,
                        s => s,
                    };
                    u[6..8].copy_from_slice(&sum.to_be_bytes());
                    self.send_ip_raw(src, dst_ip, IP_PROTO_UDP, &u, true);
                }
                WgAction::DeliverInnerIp(inner_pkt) => {
                    self.input_ipv4(&inner_pkt, true);
                }
            }
        }
    }

    /// An IPv4 packet in an Ethernet frame (or WireGuard tunnel), to the wire or to this machine.
    fn send_ip(&mut self, src: [u8; 4], dst: [u8; 4], proto: u8, l4: &[u8]) {
        self.send_ip_raw(src, dst, proto, l4, false);
    }

    fn send_ip_raw(&mut self, src: [u8; 4], dst: [u8; 4], proto: u8, l4: &[u8], bypass_tunnel: bool) {
        let local = self.is_local(dst);
        let total = (20 + l4.len()) as u16;
        let ident = self.ident;
        self.ident = self.ident.wrapping_add(1);
        let mut ip = [0x45, 0, (total >> 8) as u8, total as u8, (ident >> 8) as u8, ident as u8, 0x40, 0, 64, proto, 0, 0, src[0], src[1], src[2], src[3], dst[0], dst[1], dst[2], dst[3]];
        let sum = checksum(&[&ip]);
        ip[10..12].copy_from_slice(&sum.to_be_bytes());
        let mut ipv4 = Vec::with_capacity(20 + l4.len());
        ipv4.extend_from_slice(&ip);
        ipv4.extend_from_slice(l4);

        if local {
            let mut f = Vec::with_capacity(14 + ipv4.len());
            f.extend_from_slice(&self.cfg.local_mac);
            f.extend_from_slice(&self.cfg.local_mac);
            f.extend_from_slice(&[0x08, 0x00]);
            f.extend_from_slice(&ipv4);
            self.loopback.push_back(f);
            return;
        }
        // L2 broadcast & multicast stay on the local link (never tunneled into WireGuard).
        if self.is_subnet_broadcast(dst) {
            self.emit_eth_ipv4([0xFF; 6], &ipv4);
            return;
        }
        if (dst[0] & 0xF0) == 0xE0 {
            let mcast_mac = [0x01, 0x00, 0x5E, dst[1] & 0x7F, dst[2], dst[3]];
            self.emit_eth_ipv4(mcast_mac, &ipv4);
            return;
        }
        // WireGuard tunnel interception (outer WG packets set bypass_tunnel=true to avoid loops).
        if !bypass_tunnel && self.wg.as_ref().is_some_and(|w| w.matches_route(dst)) {
            let now = self.now;
            let utc_ns = Self::current_utc_ns();
            let rand = self.wg_rand64();
            let wg_port = self.wg.as_ref().unwrap().listen_port;
            let actions = self.wg.as_mut().unwrap().encapsulate(&ipv4, now, utc_ns, &rand);
            self.handle_wg_actions(actions, wg_port);
            return;
        }
        // L2 MAC resolution: ARP cache (on-link vs gateway).
        let next_hop = if self.is_on_link(dst) || self.cfg.gateway_ip == [0; 4] {
            dst
        } else {
            self.cfg.gateway_ip
        };
        if let Some(mac) = self.arp.lookup(next_hop, self.now) {
            self.emit_eth_ipv4(mac, &ipv4);
        } else if next_hop == self.cfg.gateway_ip && self.cfg.gateway_mac != [0; 6] {
            self.emit_eth_ipv4(self.cfg.gateway_mac, &ipv4);
        } else {
            self.arp.queue_pending(next_hop, ipv4);
            self.emit_arp(1, [0; 6], next_hop);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn segment(&mut self, local: Addr, remote: Addr, seq: u32, ack: u32, flags: u8, window: u16, mss: Option<u16>, payload: &[u8]) {
        let hdr_len = if mss.is_some() { 24 } else { 20 };
        let mut t = Vec::with_capacity(hdr_len + payload.len());
        t.extend_from_slice(&local.1.to_be_bytes());
        t.extend_from_slice(&remote.1.to_be_bytes());
        t.extend_from_slice(&seq.to_be_bytes());
        t.extend_from_slice(&ack.to_be_bytes());
        t.push(((hdr_len / 4) as u8) << 4);
        t.push(flags);
        t.extend_from_slice(&window.to_be_bytes());
        t.extend_from_slice(&[0, 0, 0, 0]);
        if let Some(mss) = mss {
            t.extend_from_slice(&[2, 4]);
            t.extend_from_slice(&mss.to_be_bytes());
        }
        t.extend_from_slice(payload);
        let sum = l4_checksum(local.0, remote.0, IP_PROTO_TCP, &t);
        t[16..18].copy_from_slice(&sum.to_be_bytes());
        self.send_ip(local.0, remote.0, IP_PROTO_TCP, &t);
    }

    /// An ACK of the connection's current state, its window advertised.
    fn ack(&mut self, id: u32) {
        let sock = self.sock_mut(id).unwrap();
        let local = sock.local;
        let tcp = sock.tcp_mut().unwrap();
        tcp.adv_wnd = tcp.window();
        let (remote, seq, ack, window) = (tcp.remote, tcp.snd_nxt, tcp.rcv_nxt, tcp.window() as u16);
        self.segment(local, remote, seq, ack, TCP_ACK, window, None, &[]);
    }

    /// Resets the connection: a RST goes to the peer (when it was synchronized), the socket
    /// is dead with `error` pending (0: none).
    fn reset(&mut self, id: u32, error: i32) {
        let sock = self.sock_mut(id).unwrap();
        let local = sock.local;
        if error != 0 {
            sock.error = error;
        }
        let tcp = sock.tcp_mut().unwrap();
        let send_rst = !matches!(tcp.state, TcpState::Closed | TcpState::Listen | TcpState::SynSent | TcpState::TimeWait);
        let (remote, seq, ack) = (tcp.remote, tcp.snd_nxt, tcp.rcv_nxt);
        tcp.state = TcpState::Closed;
        tcp.dead = true;
        tcp.deadline = None;
        tcp.tx.clear();
        if send_rst {
            self.segment(local, remote, seq, ack, TCP_RST | TCP_ACK, 0, None, &[]);
        }
    }

    /// Sends what the window allows of the unsent data, then the FIN when it is due.
    /// `probe`: a timer for a closed window, which sends one byte into it.
    fn output(&mut self, id: u32, probe: bool) {
        let now = self.now;
        loop {
            let remote_ip = self.sock(id).unwrap().tcp().unwrap().remote.0;
            let link_mss = self.mss_for_dst(remote_ip);
            let sock = self.sock_mut(id).unwrap();
            let local = sock.local;
            let tcp = sock.tcp_mut().unwrap();
            if !tcp.synchronized() {
                return;
            }
            let sent = tcp.sent_data();
            let unsent = tcp.tx.len().saturating_sub(sent);
            let in_flight = tcp.snd_nxt.wrapping_sub(tcp.snd_una) as usize;
            let mut room = (tcp.snd_wnd as usize).saturating_sub(in_flight);
            if probe && room == 0 && in_flight == 0 {
                room = 1;
            }
            if unsent > 0 && room > 0 && !tcp.fin_sent {
                let n = unsent.min(room).min(tcp.peer_mss.min(link_mss));
                let payload: Vec<u8> = tcp.tx.range(sent..sent + n).copied().collect();
                let flags = TCP_ACK | if n == unsent { TCP_PSH } else { 0 };
                let (remote, seq, ack) = (tcp.remote, tcp.snd_nxt, tcp.rcv_nxt);
                tcp.snd_nxt = tcp.snd_nxt.wrapping_add(n as u32);
                tcp.adv_wnd = tcp.window();
                let window = tcp.window() as u16;
                if tcp.deadline.is_none() {
                    tcp.deadline = Some(now + tcp.rto);
                }
                self.segment(local, remote, seq, ack, flags, window, None, &payload);
                if probe {
                    return;
                }
                continue;
            }
            if unsent > 0 && room == 0 && in_flight == 0 && tcp.deadline.is_none() {
                tcp.deadline = Some(now + tcp.rto); // the probe timer of a closed window
            }
            if unsent == 0 && tcp.fin_queued && !tcp.fin_sent {
                let (remote, seq, ack) = (tcp.remote, tcp.snd_nxt, tcp.rcv_nxt);
                tcp.snd_nxt = tcp.snd_nxt.wrapping_add(1);
                tcp.fin_sent = true;
                tcp.state = match tcp.state {
                    TcpState::Established => TcpState::FinWait1,
                    TcpState::CloseWait => TcpState::LastAck,
                    other => other,
                };
                tcp.adv_wnd = tcp.window();
                let window = tcp.window() as u16;
                if tcp.deadline.is_none() {
                    tcp.deadline = Some(now + tcp.rto);
                }
                self.segment(local, remote, seq, ack, TCP_FIN | TCP_ACK, window, None, &[]);
            }
            return;
        }
    }

    fn send_datagram(&mut self, id: u32, data: &[u8], dst: Option<Addr>) -> isize {
        if data.len() > UDP_MAX_PAYLOAD {
            return -EMSGSIZE as isize;
        }
        let sock = self.sock(id).unwrap();
        let Kind::Udp(udp) = &sock.kind else { return -EINVAL as isize };
        let Some(dst) = dst.or(udp.remote) else { return -EDESTADDRREQ as isize };
        if !sock.bound {
            let Some(port) = self.ephemeral_port(false) else { return -EADDRINUSE as isize };
            let sock = self.sock_mut(id).unwrap();
            sock.local.1 = port;
            sock.bound = true;
        }
        let local = self.sock(id).unwrap().local;
        let src = self.source_ip(dst.0, local.0);
        let mut u = Vec::with_capacity(8 + data.len());
        u.extend_from_slice(&local.1.to_be_bytes());
        u.extend_from_slice(&dst.1.to_be_bytes());
        u.extend_from_slice(&((8 + data.len()) as u16).to_be_bytes());
        u.extend_from_slice(&[0, 0]);
        u.extend_from_slice(data);
        let sum = match l4_checksum(src, dst.0, IP_PROTO_UDP, &u) {
            0 => 0xFFFF,
            sum => sum,
        };
        u[6..8].copy_from_slice(&sum.to_be_bytes());
        self.send_ip(src, dst.0, IP_PROTO_UDP, &u);
        data.len() as isize
    }

    // --- frames in ------------------------------------------------------------------------------

    fn run_loopback(&mut self) {
        while let Some(frame) = self.loopback.pop_front() {
            self.input(&frame);
        }
    }

    fn input(&mut self, f: &[u8]) {
        if f.len() < 14 {
            return;
        }
        match [f[12], f[13]] {
            [0x08, 0x06] => self.input_arp(&f[14..]),
            [0x08, 0x00] => self.input_ipv4(&f[14..], false),
            _ => {}
        }
    }

    fn input_arp(&mut self, arp: &[u8]) {
        if arp.len() < 28 || arp[0..6] != [0, 1, 8, 0, 6, 4] {
            return;
        }
        let op = u16::from_be_bytes([arp[6], arp[7]]);
        let sender_mac: [u8; 6] = arp[8..14].try_into().unwrap();
        let sender_ip: [u8; 4] = arp[14..18].try_into().unwrap();
        let target_ip: [u8; 4] = arp[24..28].try_into().unwrap();
        let now = self.now;
        self.arp.learn(sender_ip, sender_mac, now);
        let pending = self.arp.take_pending(sender_ip);
        for pkt in pending {
            self.emit_eth_ipv4(sender_mac, &pkt);
        }
        if op == 1 && self.cfg.local_ip != [0; 4] && target_ip == self.cfg.local_ip {
            self.emit_arp(2, sender_mac, sender_ip);
        }
    }

    fn input_ipv4(&mut self, ip: &[u8], from_tunnel: bool) {
        if ip.len() < 20 {
            return;
        }
        let ihl = usize::from(ip[0] & 0x0F) * 4;
        let total = usize::from(u16::from_be_bytes([ip[2], ip[3]]));
        if ip[0] >> 4 != 4 || ihl < 20 || total < ihl || total > ip.len() || checksum(&[&ip[..ihl]]) != 0 {
            return;
        }
        if u16::from_be_bytes([ip[6], ip[7]]) & 0x3FFF != 0 {
            return;
        }
        let src: [u8; 4] = ip[12..16].try_into().unwrap();
        let dst: [u8; 4] = ip[16..20].try_into().unwrap();
        let l4 = &ip[ihl..total];
        let no_udp_checksum = ip[9] == IP_PROTO_UDP && l4.len() >= 8 && l4[6] == 0 && l4[7] == 0;
        if !no_udp_checksum && l4_checksum(src, dst, ip[9], l4) != 0 {
            return;
        }
        let is_loc = self.is_local(dst);
        let is_bcast_or_mcast = self.is_subnet_broadcast(dst) || (dst[0] & 0xF0) == 0xE0;
        match ip[9] {
            IP_PROTO_TCP if is_loc && l4.len() >= 20 => self.tcp_input(src, dst, l4),
            IP_PROTO_UDP if (is_loc || is_bcast_or_mcast) && l4.len() >= 8 => {
                if !from_tunnel && is_loc {
                    let sport = u16::from_be_bytes([l4[0], l4[1]]);
                    let dport = u16::from_be_bytes([l4[2], l4[3]]);
                    let ulen = usize::from(u16::from_be_bytes([l4[4], l4[5]]));
                    if ulen >= 8 && ulen <= l4.len() && self.wg.as_ref().is_some_and(|w| w.listen_port == dport) {
                        let now = self.now;
                        let utc_ns = Self::current_utc_ns();
                        let rand = self.wg_rand64();
                        let actions = self.wg.as_mut().unwrap().on_udp(src, sport, &l4[8..ulen], now, utc_ns, &rand);
                        self.handle_wg_actions(actions, dport);
                        return;
                    }
                }
                self.udp_input(src, dst, l4);
            }
            _ => {}
        }
    }

    fn udp_input(&mut self, src: [u8; 4], dst: [u8; 4], u: &[u8]) {
        let sport = u16::from_be_bytes([u[0], u[1]]);
        let dport = u16::from_be_bytes([u[2], u[3]]);
        let len = usize::from(u16::from_be_bytes([u[4], u[5]]));
        if len < 8 || len > u.len() {
            return;
        }
        let is_mcast = (dst[0] & 0xF0) == 0xE0;
        let is_bcast = self.is_subnet_broadcast(dst);
        let found = self.socks.iter_mut().flatten().find(|s| {
            let Kind::Udp(udp) = &s.kind else { return false };
            s.local.1 == dport
                && (s.local.0 == [0; 4]
                    || s.local.0 == dst
                    || is_bcast
                    || (is_mcast && (s.local.0 == [0; 4] || udp.multicast_groups.contains(&dst))))
        });
        let Some(Sock { kind: Kind::Udp(udp), .. }) = found else { return };
        if udp.remote.is_some_and(|r| r != (src, sport)) {
            return;
        }
        if udp.queued + (len - 8) > UDP_QUEUE_BYTES {
            self.udp_dropped += 1;
            return;
        }
        udp.queued += len - 8;
        udp.queue.push_back(((src, sport), u[8..len].to_vec()));
    }

    fn find_connection(&self, local: Addr, remote: Addr) -> Option<u32> {
        (0..self.socks.len() as u32).find(|&i| {
            self.sock(i).is_some_and(|s| s.local == local && s.tcp().is_some_and(|t| t.remote == remote && !matches!(t.state, TcpState::Closed | TcpState::Listen)))
        })
    }

    fn find_listener(&self, local: Addr) -> Option<u32> {
        (0..self.socks.len() as u32).find(|&i| self.sock(i).is_some_and(|s| s.local.1 == local.1 && (s.local.0 == [0; 4] || s.local.0 == local.0) && s.tcp().is_some_and(|t| t.state == TcpState::Listen)))
    }

    /// The answer to a segment no connection takes (RFC 9293 3.10.7.1).
    fn refuse(&mut self, local: Addr, remote: Addr, seq: u32, ack: u32, flags: u8, len: u32) {
        if flags & TCP_RST != 0 {
            return;
        }
        if flags & TCP_ACK != 0 {
            self.segment(local, remote, ack, 0, TCP_RST, 0, None, &[]);
        } else {
            let seg_len = len + u32::from(flags & TCP_SYN != 0) + u32::from(flags & TCP_FIN != 0);
            self.segment(local, remote, 0, seq.wrapping_add(seg_len), TCP_RST | TCP_ACK, 0, None, &[]);
        }
    }

    fn tcp_input(&mut self, src: [u8; 4], dst: [u8; 4], t: &[u8]) {
        let remote = (src, u16::from_be_bytes([t[0], t[1]]));
        let local = (dst, u16::from_be_bytes([t[2], t[3]]));
        let seq = u32::from_be_bytes([t[4], t[5], t[6], t[7]]);
        let ack = u32::from_be_bytes([t[8], t[9], t[10], t[11]]);
        let off = usize::from(t[12] >> 4) * 4;
        let flags = t[13];
        let window = u32::from(u16::from_be_bytes([t[14], t[15]]));
        if off < 20 || off > t.len() {
            return;
        }
        let payload = &t[off..];
        let mut mss = None;
        let mut opts = &t[20..off];
        while let [kind, rest @ ..] = opts {
            match kind {
                0 => break,
                1 => opts = rest,
                _ => {
                    let Some(&len) = rest.first() else { break };
                    if len < 2 || usize::from(len) > opts.len() {
                        break;
                    }
                    if *kind == 2 && len == 4 {
                        mss = Some(usize::from(u16::from_be_bytes([opts[2], opts[3]])));
                    }
                    opts = &opts[usize::from(len)..];
                }
            }
        }
        if let Some(id) = self.find_connection(local, remote) {
            self.tcp_segment(id, seq, ack, flags, window, mss, payload);
            return;
        }
        let Some(listener) = self.find_listener(local) else {
            self.refuse(local, remote, seq, ack, flags, payload.len() as u32);
            return;
        };
        if flags & TCP_RST != 0 {
            return;
        }
        if flags & TCP_ACK != 0 || flags & TCP_SYN == 0 {
            self.refuse(local, remote, seq, ack, flags, payload.len() as u32);
            return;
        }
        // A SYN to a listener: a new connection, when the backlog has room.
        let pending = self.children_of(listener).len();
        let backlog = self.sock(listener).unwrap().tcp().unwrap().backlog;
        if pending >= backlog {
            return; // the client tries again
        }
        let iss = self.isn();
        let now = self.now;
        let link_mss = self.mss_for_dst(remote.0);
        let mut tcp = Tcp::new();
        tcp.state = TcpState::SynRcvd;
        tcp.remote = remote;
        tcp.iss = iss;
        tcp.snd_una = iss;
        tcp.snd_nxt = iss.wrapping_add(1);
        tcp.snd_wnd = window;
        tcp.peer_mss = mss.unwrap_or(536).clamp(64, link_mss);
        tcp.rcv_nxt = seq.wrapping_add(1);
        tcp.parent = Some(listener);
        tcp.deadline = Some(now + RTO_MIN_MS);
        let rcv_nxt = tcp.rcv_nxt;
        let sock = Sock { kind: Kind::Tcp(Box::new(tcp)), local, bound: false, reuse: false, user_open: false, error: 0 };
        let id = match self.socks.iter().position(Option::is_none) {
            Some(free) => {
                self.socks[free] = Some(sock);
                free
            }
            None => {
                self.socks.push(Some(sock));
                self.socks.len() - 1
            }
        } as u32;
        let _ = id;
        self.segment(local, remote, iss, rcv_nxt, TCP_SYN | TCP_ACK, RX_CAP as u16, Some(link_mss as u16), &[]);
    }

    /// A segment of connection `id`.
    #[allow(clippy::too_many_arguments)]
    fn tcp_segment(&mut self, id: u32, seq: u32, ack: u32, flags: u8, window: u32, mss: Option<usize>, payload: &[u8]) {
        let now = self.now;
        let local = self.sock(id).unwrap().local;
        let remote_ip = self.sock(id).unwrap().tcp().unwrap().remote.0;
        let link_mss = self.mss_for_dst(remote_ip);
        let tcp = self.sock_mut(id).unwrap().tcp_mut().unwrap();

        if tcp.state == TcpState::SynSent {
            let ack_ok = flags & TCP_ACK != 0 && ack == tcp.snd_nxt;
            if flags & TCP_ACK != 0 && !ack_ok {
                if flags & TCP_RST == 0 {
                    let remote = tcp.remote;
                    self.segment(local, remote, ack, 0, TCP_RST, 0, None, &[]);
                }
                return;
            }
            if flags & TCP_RST != 0 {
                if ack_ok {
                    self.reset(id, ECONNREFUSED);
                }
                return;
            }
            if flags & TCP_SYN == 0 || !ack_ok {
                return; // a simultaneous open is not made here
            }
            tcp.rcv_nxt = seq.wrapping_add(1);
            tcp.snd_una = ack;
            tcp.snd_wnd = window;
            tcp.peer_mss = mss.unwrap_or(536).clamp(64, link_mss);
            tcp.state = TcpState::Established;
            tcp.deadline = None;
            tcp.retries = 0;
            tcp.rto = RTO_MIN_MS;
            self.ack(id);
            self.output(id, false);
            return;
        }

        let seg_len = payload.len() as u32 + u32::from(flags & TCP_FIN != 0);
        // RST: taken when it is at the next expected byte (RFC 5961's check, simplified).
        if flags & TCP_RST != 0 {
            if seq == tcp.rcv_nxt || (seq_le(tcp.rcv_nxt, seq) && seq_lt(seq, tcp.rcv_nxt.wrapping_add(tcp.window() as u32))) {
                if let Some(parent) = tcp.parent {
                    // a connection nobody accepted: off its listener's queue, then gone
                    if let Some(listener) = self.sock_mut(parent).and_then(Sock::tcp_mut) {
                        listener.accept_q.retain(|&c| c != id);
                    }
                    self.socks[id as usize] = None;
                } else {
                    let error = if tcp.state == TcpState::SynRcvd { ECONNREFUSED } else { ECONNRESET };
                    let sock = self.sock_mut(id).unwrap();
                    sock.error = error;
                    let tcp = sock.tcp_mut().unwrap();
                    tcp.state = TcpState::Closed;
                    tcp.dead = true;
                    tcp.deadline = None;
                    tcp.tx.clear();
                    self.reap(id);
                }
            }
            return;
        }
        if flags & TCP_SYN != 0 {
            // A SYN on a synchronized connection (or the client's retransmitted SYN in
            // SYN-RECEIVED): answered with an ACK of what we have.
            if tcp.state == TcpState::SynRcvd {
                let (remote, iss, rcv_nxt) = (tcp.remote, tcp.iss, tcp.rcv_nxt);
                self.segment(local, remote, iss, rcv_nxt, TCP_SYN | TCP_ACK, RX_CAP as u16, Some(link_mss as u16), &[]);
            } else {
                self.ack(id);
            }
            return;
        }
        if flags & TCP_ACK == 0 {
            return;
        }

        // The ACK field.
        if tcp.state == TcpState::SynRcvd {
            if ack != tcp.snd_nxt {
                let remote = tcp.remote;
                self.segment(local, remote, ack, 0, TCP_RST, 0, None, &[]);
                return;
            }
            tcp.state = TcpState::Established;
            tcp.snd_una = ack;
            tcp.snd_wnd = window;
            tcp.deadline = None;
            tcp.retries = 0;
            tcp.rto = RTO_MIN_MS;
            if let Some(parent) = tcp.parent {
                if let Some(queue) = self.sock_mut(parent).and_then(Sock::tcp_mut) {
                    queue.accept_q.push_back(id);
                }
            }
        }
        let tcp = self.sock_mut(id).unwrap().tcp_mut().unwrap();
        if seq_lt(tcp.snd_una, ack) && seq_le(ack, tcp.snd_nxt) {
            let mut acked = ack.wrapping_sub(tcp.snd_una) as usize;
            let fin_acked = tcp.fin_sent && ack == tcp.snd_nxt;
            if fin_acked {
                acked -= 1;
            }
            let acked = acked.min(tcp.tx.len());
            tcp.tx.drain(..acked);
            tcp.snd_una = ack;
            tcp.snd_wnd = window;
            tcp.retries = 0;
            tcp.dup_acks = 0;
            tcp.rto = RTO_MIN_MS;
            tcp.deadline = if tcp.snd_una == tcp.snd_nxt { None } else { Some(now + tcp.rto) };
            if fin_acked {
                tcp.state = match tcp.state {
                    TcpState::FinWait1 => TcpState::FinWait2,
                    TcpState::Closing => TcpState::TimeWait,
                    TcpState::LastAck => TcpState::Closed,
                    other => other,
                };
                match tcp.state {
                    TcpState::TimeWait => tcp.deadline = Some(now + TIME_WAIT_MS),
                    TcpState::FinWait2 => tcp.deadline = Some(now + FIN_WAIT2_MS),
                    _ => {}
                }
            }
        } else if ack == tcp.snd_una {
            let was = tcp.snd_wnd;
            tcp.snd_wnd = window;
            if payload.is_empty() && flags & TCP_FIN == 0 && tcp.snd_nxt != tcp.snd_una && window == was {
                tcp.dup_acks += 1;
                if tcp.dup_acks == 3 {
                    // Fast retransmit: the oldest segment again.
                    // Never past what was sent (`snd_nxt`): a small send window holds the rest.
                    let n = tcp.tx.len().min(tcp.sent_data()).min(tcp.peer_mss.min(link_mss));
                    if n > 0 {
                        let data: Vec<u8> = tcp.tx.range(..n).copied().collect();
                        let (remote, una, rcv_nxt, wnd) = (tcp.remote, tcp.snd_una, tcp.rcv_nxt, tcp.window() as u16);
                        self.segment(local, remote, una, rcv_nxt, TCP_ACK, wnd, None, &data);
                    }
                }
            }
        } else if seq_lt(tcp.snd_nxt, ack) {
            self.ack(id); // an ACK of something never sent
            return;
        }
        let tcp = self.sock_mut(id).unwrap().tcp_mut().unwrap();
        if tcp.state == TcpState::Closed {
            self.reap(id);
            return;
        }

        // The data and the FIN, in order only.
        let mut need_ack = false;
        if seg_len > 0 {
            need_ack = true;
            let receiving = matches!(tcp.state, TcpState::Established | TcpState::FinWait1 | TcpState::FinWait2);
            let skip = tcp.rcv_nxt.wrapping_sub(seq) as usize;
            if receiving && seq_le(seq, tcp.rcv_nxt) && skip <= payload.len() {
                let fresh = &payload[skip..];
                let take = fresh.len().min(RX_CAP - tcp.rx.len());
                if !tcp.read_shutdown {
                    tcp.rx.extend(&fresh[..take]);
                }
                tcp.rcv_nxt = tcp.rcv_nxt.wrapping_add(take as u32);
                if flags & TCP_FIN != 0 && take == fresh.len() {
                    tcp.rcv_nxt = tcp.rcv_nxt.wrapping_add(1);
                    tcp.rx_closed = true;
                    tcp.state = match tcp.state {
                        TcpState::Established => TcpState::CloseWait,
                        TcpState::FinWait1 if tcp.snd_una == tcp.snd_nxt => TcpState::TimeWait,
                        TcpState::FinWait1 => TcpState::Closing,
                        TcpState::FinWait2 => TcpState::TimeWait,
                        other => other,
                    };
                    if tcp.state == TcpState::TimeWait {
                        tcp.deadline = Some(now + TIME_WAIT_MS);
                    }
                }
            } else if tcp.state == TcpState::TimeWait && flags & TCP_FIN != 0 {
                tcp.deadline = Some(now + TIME_WAIT_MS); // the peer's FIN again: our ACK was lost
            }
        }
        if need_ack {
            self.ack(id);
        }
        self.output(id, false);
    }

    /// Frees a socket whose connection ended and whose descriptor is gone.
    fn reap(&mut self, id: u32) {
        let Some(sock) = self.sock(id) else { return };
        let ended = sock.tcp().is_some_and(|t| t.state == TcpState::Closed || t.dead);
        if ended && !sock.user_open && sock.tcp().is_some_and(|t| t.parent.is_none()) {
            self.socks[id as usize] = None;
        }
    }

    /// Runs the timers due now; returns when the next one is due.
    fn timers(&mut self) -> Option<u64> {
        let now = self.now;
        if self.wg.is_some() {
            let utc_ns = Self::current_utc_ns();
            let rand = self.wg_rand64();
            let wg_port = self.wg.as_ref().unwrap().listen_port;
            let actions = self.wg.as_mut().unwrap().poll_timers(now, utc_ns, &rand);
            self.handle_wg_actions(actions, wg_port);
        }
        for id in 0..self.socks.len() as u32 {
            let Some(sock) = self.sock_mut(id) else { continue };
            let local = sock.local;
            let user_open = sock.user_open;
            let Some(tcp) = sock.tcp_mut() else { continue };
            let Some(deadline) = tcp.deadline.filter(|&d| d <= now) else { continue };
            let _ = deadline;
            tcp.deadline = None;
            let remote_ip = tcp.remote.0;
            let link_mss = self.mss_for_dst(remote_ip);
            let tcp = self.sock_mut(id).unwrap().tcp_mut().unwrap();
            match tcp.state {
                TcpState::TimeWait => {
                    tcp.state = TcpState::Closed;
                    if !user_open {
                        self.socks[id as usize] = None;
                    }
                }
                TcpState::FinWait2 => {
                    // The peer never closed its side: the orphan goes.
                    if !user_open {
                        self.reset(id, 0);
                        self.socks[id as usize] = None;
                    }
                }
                TcpState::SynSent | TcpState::SynRcvd => {
                    tcp.retries += 1;
                    if tcp.retries > MAX_RETRIES {
                        if tcp.parent.is_some() {
                            self.socks[id as usize] = None;
                        } else {
                            self.reset(id, ETIMEDOUT);
                        }
                        continue;
                    }
                    tcp.rto = (tcp.rto * 2).min(RTO_MAX_MS);
                    tcp.deadline = Some(now + tcp.rto);
                    let (remote, iss, rcv_nxt) = (tcp.remote, tcp.iss, tcp.rcv_nxt);
                    if tcp.state == TcpState::SynSent {
                        self.segment(local, remote, iss, 0, TCP_SYN, RX_CAP as u16, Some(link_mss as u16), &[]);
                    } else {
                        self.segment(local, remote, iss, rcv_nxt, TCP_SYN | TCP_ACK, RX_CAP as u16, Some(link_mss as u16), &[]);
                    }
                }
                _ if tcp.synchronized() => {
                    let in_flight = tcp.snd_nxt != tcp.snd_una;
                    let closed_window = tcp.snd_wnd == 0;
                    if !closed_window {
                        tcp.retries += 1;
                    }
                    if tcp.retries > MAX_RETRIES {
                        self.reset(id, if in_flight { ECONNRESET } else { ETIMEDOUT });
                        self.reap(id);
                        continue;
                    }
                    tcp.rto = (tcp.rto * 2).min(RTO_MAX_MS);
                    if in_flight {
                        // Go back to the oldest unacknowledged byte and send from there.
                        tcp.snd_nxt = tcp.snd_una;
                        if tcp.fin_sent {
                            tcp.fin_sent = false;
                        }
                        tcp.deadline = Some(now + tcp.rto);
                        self.output(id, closed_window);
                    } else {
                        self.output(id, true);
                        let tcp = self.sock_mut(id).unwrap().tcp_mut().unwrap();
                        if tcp.deadline.is_none() && !tcp.tx.is_empty() {
                            tcp.deadline = Some(now + tcp.rto);
                        }
                    }
                }
                _ => {}
            }
        }
        self.socks.iter().flatten().filter_map(|s| s.tcp().and_then(|t| t.deadline)).min()
    }

    fn events(&self, id: u32) -> i16 {
        let Some(sock) = self.sock(id) else { return POLLERR | POLLHUP };
        let mut ev = 0;
        if sock.error != 0 {
            ev |= POLLERR;
        }
        match &sock.kind {
            Kind::Udp(udp) => {
                if !udp.queue.is_empty() {
                    ev |= POLLIN;
                }
                ev |= POLLOUT;
            }
            Kind::Tcp(t) => {
                match t.state {
                    TcpState::Listen => {
                        if !t.accept_q.is_empty() {
                            ev |= POLLIN;
                        }
                    }
                    TcpState::SynSent | TcpState::SynRcvd => {}
                    _ => {
                        if !t.rx.is_empty() || t.rx_closed || t.read_shutdown || t.dead {
                            ev |= POLLIN;
                        }
                        let writable = matches!(t.state, TcpState::Established | TcpState::CloseWait) && !t.fin_queued && t.tx.len() < TX_CAP;
                        if writable || t.dead {
                            ev |= POLLOUT;
                        }
                        if t.dead || t.state == TcpState::Closed || (t.rx_closed && t.fin_queued) {
                            ev |= POLLHUP;
                        }
                    }
                }
            }
        }
        ev
    }
}

/// The Internet checksum (RFC 1071) of the parts as one byte string; 0 over data that holds
/// a right checksum.
fn checksum(parts: &[&[u8]]) -> u16 {
    let mut sum = 0u32;
    let mut odd: Option<u8> = None;
    for part in parts {
        for &b in part.iter() {
            match odd.take() {
                Some(hi) => sum += u32::from(u16::from_be_bytes([hi, b])),
                None => odd = Some(b),
            }
        }
    }
    if let Some(hi) = odd {
        sum += u32::from(hi) << 8;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

/// The TCP or UDP checksum with its pseudo-header.
fn l4_checksum(src: [u8; 4], dst: [u8; 4], proto: u8, l4: &[u8]) -> u16 {
    let len = (l4.len() as u16).to_be_bytes();
    checksum(&[&src, &dst, &[0, proto, len[0], len[1]], l4])
}

#[cfg(test)]
mod tests {
    use super::*;

    const A_MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
    const B_MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x02];

    fn stacks() -> (NetStack, NetStack) {
        let a = NetStack::new(NetConfig::static_ipv4(A_MAC, [10, 0, 2, 15], B_MAC, [10, 0, 2, 2]), [1; 32]);
        let b = NetStack::new(NetConfig::static_ipv4(B_MAC, [10, 0, 2, 2], A_MAC, [10, 0, 2, 15]), [2; 32]);
        (a, b)
    }

    /// The wire between two stacks, with a clock and a rule for which frames it loses.
    struct Wire {
        now: u64,
        sent: u64,
        lost: u64,
    }

    impl Wire {
        /// One round: each side's timers and queued frames cross to the other (each frame
        /// `lose` says no to), then the clock moves on 10 ms.
        fn round(&mut self, a: &NetStack, b: &NetStack, lose: &mut dyn FnMut(u64, &[u8]) -> bool) {
            let mut from_a = Vec::new();
            a.poll_timers(self.now, &mut from_a);
            a.take_tx(&mut from_a);
            let mut from_b = Vec::new();
            b.poll_timers(self.now, &mut from_b);
            b.take_tx(&mut from_b);
            while !from_a.is_empty() || !from_b.is_empty() {
                let mut next_a = Vec::new();
                let mut next_b = Vec::new();
                for f in from_a.drain(..) {
                    self.sent += 1;
                    if lose(self.sent, &f) {
                        self.lost += 1;
                    } else {
                        b.on_rx_frame(&f, self.now, &mut next_b);
                    }
                }
                for f in from_b.drain(..) {
                    self.sent += 1;
                    if lose(self.sent, &f) {
                        self.lost += 1;
                    } else {
                        a.on_rx_frame(&f, self.now, &mut next_a);
                    }
                }
                from_a = next_a;
                from_b = next_b;
            }
            self.now += 10;
        }
    }

    fn addr(ip: [u8; 4]) -> u32 {
        ip_be(ip)
    }

    fn is_syn(f: &[u8]) -> bool {
        f.len() >= 54 && f[23] == IP_PROTO_TCP && f[47] & TCP_SYN != 0
    }

    fn has_payload(f: &[u8]) -> bool {
        f.len() > 54 && f[23] == IP_PROTO_TCP
    }

    #[test]
    fn handshake_window_retransmit_and_fin() {
        let (a, b) = stacks();
        let mut wire = Wire { now: 0, sent: 0, lost: 0 };
        let listener = b.open(2, 1, 0) as u32;
        assert_eq!(b.set_opt(listener, OPT_REUSEADDR, 1), 0);
        assert_eq!(b.bind(listener, 0, 7000), 0, "bind 0.0.0.0:7000");
        assert_eq!(b.listen(listener, 16), 0);
        let second = b.open(2, 1, 0) as u32;
        assert_eq!(b.bind(second, 0, 7000), -EADDRINUSE, "a second listener on the port");
        b.close(second);

        // The handshake, its first SYN lost: the SYN goes again after the RTO.
        let client = a.open(2, 1, 0) as u32;
        assert_eq!(a.connect(client, addr([10, 0, 2, 2]), 7000), -EINPROGRESS);
        let mut first_syn = true;
        for _ in 0..40 {
            wire.round(&a, &b, &mut |_, f| {
                let lose = first_syn && is_syn(f);
                first_syn &= !lose;
                lose
            });
        }
        assert_eq!(wire.lost, 1, "one SYN was lost");
        assert_ne!(a.poll_events(client, POLLOUT) & POLLOUT, 0, "the client is connected after the SYN was sent again");
        let mut peer = (0, 0);
        let server = b.accept(listener, &mut peer);
        assert!(server >= 0, "the listener has the connection");
        let server = server as u32;
        assert_eq!(peer.0, addr([10, 0, 2, 15]), "the peer's address");
        let mut name = (0, 0);
        assert_eq!(a.get_addr(client, 0, &mut name), 0);
        assert!(name.1 >= EPHEMERAL_FIRST && name.0 == addr([10, 0, 2, 15]), "the client's own address");

        // 256 KiB in order across a lossy wire (every 13th data frame lost) and a reader
        // that falls behind (the window closes and opens again).
        let data: Vec<u8> = (0..256u32 << 10).map(|i| (i ^ (i >> 8)) as u8).collect();
        let (mut sent, mut got) = (0usize, Vec::new());
        let mut round = 0u64;
        let mut buf = vec![0u8; 8192];
        while got.len() < data.len() {
            round += 1;
            assert!(round < 20_000, "the transfer stalled at {} of {} bytes", got.len(), data.len());
            if sent < data.len() {
                let n = a.send(client, &data[sent..], None);
                if n > 0 {
                    sent += n as usize;
                } else {
                    assert_eq!(n, -EAGAIN as isize, "a full send buffer says EAGAIN");
                }
            }
            wire.round(&a, &b, &mut |n, f| has_payload(f) && n % 13 == 0);
            // The reader takes nothing for 30 rounds at a time, now and then.
            if (round / 30) % 4 != 3 {
                loop {
                    let mut from = (0, 0);
                    let n = b.recv(server, &mut buf, 0, &mut from);
                    if n <= 0 {
                        assert_eq!(n, -EAGAIN as isize, "an empty receive buffer says EAGAIN");
                        break;
                    }
                    got.extend_from_slice(&buf[..n as usize]);
                }
            }
        }
        assert!(got == data, "256 KiB arrived in order and intact");
        assert!(wire.lost > 10, "frames were lost on the way ({})", wire.lost);

        // FIN: the client closes its side; the server still sends, then closes too.
        assert_eq!(a.shutdown(client, 1), 0);
        for _ in 0..5 {
            wire.round(&a, &b, &mut |_, _| false);
        }
        let mut from = (0, 0);
        assert_eq!(b.recv(server, &mut buf, 0, &mut from), 0, "the server reads the end of the stream");
        assert_eq!(b.send(server, b"half-closed reply", None), 17, "the server writes after the client's FIN");
        b.close(server);
        for _ in 0..5 {
            wire.round(&a, &b, &mut |_, _| false);
        }
        let n = a.recv(client, &mut buf, 0, &mut from);
        assert_eq!(&buf[..n.max(0) as usize], b"half-closed reply", "the client reads the reply after its own FIN");
        assert_eq!(a.recv(client, &mut buf, 0, &mut from), 0, "then the end of the stream");
        a.close(client);
        for _ in 0..(TIME_WAIT_MS / 10 + 5) {
            wire.round(&a, &b, &mut |_, _| false);
        }
        assert_eq!((a.socket_count(), b.socket_count()), (0, 1), "both connections are gone after TIME_WAIT; the listener stays");

        // RST: a port nobody listens on refuses; a close with unread data resets the peer.
        let refused = a.open(2, 1, 0) as u32;
        assert_eq!(a.connect(refused, addr([10, 0, 2, 2]), 7001), -EINPROGRESS);
        wire.round(&a, &b, &mut |_, _| false);
        assert_ne!(a.poll_events(refused, POLLOUT) & POLLERR, 0, "the refused connect is an error");
        assert_eq!(a.set_opt(refused, OPT_TAKE_ERROR, 0), ECONNREFUSED, "SO_ERROR is ECONNREFUSED");
        a.close(refused);
        let client = a.open(2, 1, 0) as u32;
        a.connect(client, addr([10, 0, 2, 2]), 7000);
        for _ in 0..3 {
            wire.round(&a, &b, &mut |_, _| false);
        }
        let server = b.accept(listener, &mut peer) as u32;
        assert_eq!(a.send(client, b"unread", None), 6);
        wire.round(&a, &b, &mut |_, _| false);
        b.close(server);
        wire.round(&a, &b, &mut |_, _| false);
        assert_eq!(a.recv(client, &mut buf, 0, &mut from), -ECONNRESET as isize, "the client sees the reset");
        assert_eq!(a.send(client, b"x", None), -EPIPE as isize, "and cannot send after it");
        a.close(client);
        // A reset of a connection still in the listener's queue takes it off the queue.
        let early = a.open(2, 1, 0) as u32;
        a.connect(early, addr([10, 0, 2, 2]), 7000);
        for _ in 0..3 {
            wire.round(&a, &b, &mut |_, _| false);
        }
        a.lock().reset(early, 0);
        wire.round(&a, &b, &mut |_, _| false);
        assert_eq!(b.accept(listener, &mut peer), -EAGAIN, "the reset connection left the listener's queue");
        a.close(early);

        // This machine: 127.0.0.1 connects at once, without the wire.
        let lo_listener = a.open(2, 1, 0) as u32;
        assert_eq!(a.bind(lo_listener, addr([127, 0, 0, 1]), 9), 0);
        assert_eq!(a.listen(lo_listener, 4), 0);
        let lo_client = a.open(2, 1, 0) as u32;
        assert_eq!(a.connect(lo_client, addr([127, 0, 0, 1]), 9), 0, "a loopback connect completes in the call");
        let lo_server = a.accept(lo_listener, &mut peer) as u32;
        assert_eq!(a.send(lo_client, b"over loopback", None), 13);
        let n = a.recv(lo_server, &mut buf, 0, &mut from);
        assert_eq!(&buf[..n as usize], b"over loopback");
        let mut before = Vec::new();
        a.take_tx(&mut before);
        assert!(before.is_empty(), "nothing of the loopback connection went to the wire");

        // UDP, both ways over the wire.
        let ua = a.open(2, 2, 0) as u32;
        let ub = b.open(2, 2, 0) as u32;
        assert_eq!(b.bind(ub, 0, 5353), 0);
        assert_eq!(a.send(ua, b"datagram", Some((addr([10, 0, 2, 2]), 5353))), 8);
        wire.round(&a, &b, &mut |_, _| false);
        let n = b.recv(ub, &mut buf, 0, &mut from);
        assert_eq!((&buf[..n as usize], from.0), (&b"datagram"[..], addr([10, 0, 2, 15])), "the datagram and its sender");
        assert_eq!(b.send(ub, b"reply", Some(from)), 5);
        wire.round(&a, &b, &mut |_, _| false);
        let n = a.recv(ua, &mut buf, 0, &mut from);
        assert_eq!(&buf[..n as usize], b"reply");
        assert_eq!(banner(), "makepad-net v1");
    }

    #[test]
    fn arp_multicast_reconfigure_and_wireguard_tunnel() {
        use crate::wireguard::{CidrV4, WgConfig, WgPeerConfig};

        // 1. Dynamic ARP resolution on-link (gateway_mac=[0;6] so ARP must resolve peer MAC).
        let cfg_a = NetConfig::static_ipv4([2, 0, 0, 0, 0, 0x0A], [192, 0, 2, 10], [0; 6], [192, 0, 2, 1]);
        let cfg_b = NetConfig::static_ipv4([2, 0, 0, 0, 0, 0x0B], [192, 0, 2, 20], [0; 6], [192, 0, 2, 1]);
        let a = NetStack::new(cfg_a, [0x11; 32]);
        let b = NetStack::new(cfg_b, [0x22; 32]);
        let mut wire = Wire { now: 100, sent: 0, lost: 0 };

        let ua = a.open(2, 2, 0) as u32;
        let ub = b.open(2, 2, 0) as u32;
        assert_eq!(b.bind(ub, 0, 5000), 0);
        // Send triggers ARP request; pending datagram flushes once B answers ARP reply.
        assert_eq!(a.send(ua, b"via-arp", Some((addr([192, 0, 2, 20]), 5000))), 7);
        for _ in 0..4 {
            wire.round(&a, &b, &mut |_, _| false);
        }
        let mut buf = [0u8; 64];
        let mut from = (0, 0);
        let n = b.recv(ub, &mut buf, 0, &mut from);
        assert_eq!(&buf[..n as usize], b"via-arp");

        // 2. Multicast MAC mapping (224.0.0.251 -> 01:00:5e:00:00:fb) & delivery.
        let mb = b.open(2, 2, 0) as u32;
        assert_eq!(b.bind(mb, 0, 5353), 0);
        assert_eq!(b.set_opt(mb, OPT_ADD_MEMBERSHIP, i64::from(addr([224, 0, 0, 251]))), 0);
        assert_eq!(a.send(ua, b"mdns-ping", Some((addr([224, 0, 0, 251]), 5353))), 9);
        let mut frames = Vec::new();
        a.take_tx(&mut frames);
        assert_eq!(frames.len(), 1);
        assert_eq!(&frames[0][0..6], &[0x01, 0x00, 0x5E, 0x00, 0x00, 0xFB]);
        let mut reply_tx = Vec::new();
        b.on_rx_frame(&frames[0], wire.now, &mut reply_tx);
        let n = b.recv(mb, &mut buf, 0, &mut from);
        assert_eq!(&buf[..n as usize], b"mdns-ping");

        // 3. Reconfigure IP dynamically (DHCP bind).
        let mut new_cfg = a.config();
        new_cfg.local_ip = [192, 0, 2, 55];
        a.reconfigure(new_cfg);
        assert_eq!(a.config().local_ip, [192, 0, 2, 55]);

        // 4. WireGuard L3 tunnel between A (198.51.100.1) and B (198.51.100.2) over UDP 51820.
        let priv_a = [0x41u8; 32];
        let priv_b = [0x42u8; 32];
        let pub_a = crate::crypto::x25519_public(&priv_a);
        let pub_b = crate::crypto::x25519_public(&priv_b);
        a.install_wireguard(WgConfig {
            private_key: priv_a,
            listen_port: 51820,
            tunnel_ip: [198, 51, 100, 1],
            peers: vec![WgPeerConfig {
                public_key: pub_b,
                preshared_key: [0x77; 32],
                endpoint: Some(([192, 0, 2, 20], 51820)),
                allowed_ips: vec![CidrV4 { network: [198, 51, 100, 0], prefix_len: 24 }],
                persistent_keepalive_secs: 0,
            }],
        });
        b.install_wireguard(WgConfig {
            private_key: priv_b,
            listen_port: 51820,
            tunnel_ip: [198, 51, 100, 2],
            peers: vec![WgPeerConfig {
                public_key: pub_a,
                preshared_key: [0x77; 32],
                endpoint: Some(([192, 0, 2, 55], 51820)),
                allowed_ips: vec![CidrV4 { network: [198, 51, 100, 0], prefix_len: 24 }],
                persistent_keepalive_secs: 0,
            }],
        });
        let w_srv = b.open(2, 2, 0) as u32;
        assert_eq!(b.bind(w_srv, addr([198, 51, 100, 2]), 9999), 0);
        let w_cli = a.open(2, 2, 0) as u32;
        assert_eq!(a.send(w_cli, b"secret-wg-udp", Some((addr([198, 51, 100, 2]), 9999))), 13);
        for _ in 0..8 {
            wire.round(&a, &b, &mut |_, _| false);
        }
        let n = b.recv(w_srv, &mut buf, 0, &mut from);
        assert_eq!(&buf[..n as usize], b"secret-wg-udp");
        assert_eq!(from.0, addr([198, 51, 100, 1]));
    }
}
