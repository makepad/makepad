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
//! - TCP negotiates window scaling and selective acknowledgements. Each
//!   connection has its own NewReno send clock, loss timers and reassembly.
//! - A read-locked index maps endpoints to socket handles. A socket lock
//!   protects just that connection, including readiness and timer changes.
//!   The table precedes socket locks, which precede link and timer locks.
//!   Loopback and tunnel input always run after unlocking the sender.

#[path = "congestion.rs"]
mod congestion;
#[path = "packet_pool.rs"]
mod packet_pool;

use congestion::{Block, Congestion, Loss, RTO_INITIAL_NS, RTO_MAX_NS};
use packet_pool::{checksum, copy_ring, FrameBuf, PacketPool};
use crate::wireguard::{WgAction, WgConfig, WireGuardDevice, WG_MTU};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
    /// The link's speed in Mbit/s, which bounds how fast TCP sends; 0 while the device has not
    /// said (taken as 1 GbE).
    pub link_speed_mbps: u32,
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
            link_speed_mbps: 0,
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
pub const OPT_TYPE: u32 = 0x104;
pub const OPT_RCVTIMEO: u32 = 0x105;
pub const OPT_SNDTIMEO: u32 = 0x106;
pub const OPT_POLL_GEN: u32 = 0x107;
/// `set_opt`: wakes the poll sets' waiters for a change outside the stack (a socket pair's).
pub const OPT_POLL_SIGNAL: u32 = 0x108;
/// `set_opt`: `SO_SNDBUF`, the most bytes a TCP socket holds to send (`TX_MIN..=TX_CAP`); a
/// negative `val` reads it. A listener's connections start with its value.
pub const OPT_SNDBUF: u32 = 0x109;
/// `set_opt`: `SO_RCVBUF`, the most bytes of datagrams a UDP socket holds unread
/// (`UDP_QUEUE_MIN..=UDP_QUEUE_MAX`); a negative `val` reads it. TCP's receive ring is fixed.
pub const OPT_RCVBUF: u32 = 0x10A;
const POLL_SET: u32 = 1 << 31;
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
const RX_CAP: usize = 2 << 20;
const TX_CAP: usize = 2 << 20;
const TX_MIN: usize = 16 << 10;
const WINDOW_SCALE: u8 = 6;
const WINDOW_UPDATE: usize = 16 << 10;
const MS: u64 = 1_000_000;
const ACK_DELAY_NS: u64 = 25 * MS;
const INITIAL_BURST: usize = 4;
const MAX_RETRIES: u32 = 8;
const TIME_WAIT_MS: u64 = 2000;
/// How long an orphaned connection waits in FIN_WAIT_2 for the peer's FIN.
const FIN_WAIT2_MS: u64 = 30_000;
const UDP_MAX_PAYLOAD: usize = 1472;
const UDP_QUEUE_BYTES: usize = 256 << 10;
const UDP_QUEUE_MIN: usize = 4 << 10;
const UDP_QUEUE_MAX: usize = 4 << 20;
const EPHEMERAL_FIRST: u16 = 49152;

type Addr = ([u8; 4], u16);

/// Counts and maxima across all sockets. No connection identifiers or packet contents.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct TcpIncidents {
    pub timeouts: u64,
    pub fast_retransmits: u64,
    pub max_retry_wait_ms: u64,
    pub max_outstanding: usize,
    pub zero_windows: u64,
    pub reopened: u64,
    pub max_zero_ms: u64,
    pub probes: u64,
    pub probe_retries: u64,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct RawIncidents {
    pub refused: u64,
    pub max_wait_ms: u64,
    pub errors: u64,
    pub overflow: u64,
}

/// Outgoing frames and the FIFO retained while a nonblocking Ethernet device is full.
#[derive(Default)]
pub struct RawTx {
    pub frames: Vec<Vec<u8>>,
    pending: VecDeque<Vec<u8>>,
    pending_bytes: usize,
    blocked_at: Option<u64>,
    incidents: RawIncidents,
}

impl RawTx {
    /// False requests another service pass. Stop on the first refusal and
    /// retain the unsent suffix in order, moving only the frame descriptors.
    pub fn flush(&mut self, retry_bytes: usize, now_ms: impl Fn() -> u64, send: impl FnMut(&[u8]) -> i32) -> bool {
        self.flush_into(retry_bytes, now_ms, send, drop)
    }

    fn flush_into(&mut self, retry_bytes: usize, now_ms: impl Fn() -> u64, mut send: impl FnMut(&[u8]) -> i32, mut recycle: impl FnMut(Vec<u8>)) -> bool {
        let mut frames = self.frames.drain(..);
        loop {
            let frame = if let Some(frame) = self.pending.pop_front() {
                self.pending_bytes -= frame.len();
                frame
            } else if let Some(frame) = frames.next() {
                frame
            } else {
                return true;
            };
            let rc = send(&frame);
            if let Some(start) = self.blocked_at {
                self.incidents.max_wait_ms = self.incidents.max_wait_ms.max(now_ms().saturating_sub(start));
            }
            if rc == -EAGAIN {
                self.incidents.refused += 1;
                self.blocked_at.get_or_insert_with(now_ms);
                self.pending_bytes += frame.len();
                self.pending.push_front(frame);
                for next in frames {
                    if self.pending_bytes + next.len() > retry_bytes {
                        self.incidents.overflow += 1;
                        recycle(next);
                    } else {
                        self.pending_bytes += next.len();
                        self.pending.push_back(next);
                    }
                }
                return false;
            }
            recycle(frame);
            self.blocked_at = None;
            if rc < 0 {
                self.incidents.errors += 1;
            }
        }
    }

    pub fn take_incidents(&mut self) -> RawIncidents {
        std::mem::take(&mut self.incidents)
    }
}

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
    /// Sequence number of the latest accepted window advertisement.
    window_seq: u32,
    zero_since: Option<u64>,
    /// A one-byte persist probe whose sequence the peer has not acknowledged.
    probe_pending: bool,
    peer_mss: usize,
    peer_scale: Option<u8>,
    sack: bool,
    congestion: Congestion,
    syn_ns: u64,
    pace_ns: Option<u64>,
    ack_ns: Option<u64>,
    // rx holds the readable prefix followed by holes and received ranges.
    ready: usize,
    ranges: Vec<Block>,
    recent: u32,
    pending_fin: Option<u32>,
    children: HashSet<u32>,
    /// The bytes from `snd_una` on: sent and unacknowledged, then not yet sent.
    tx: VecDeque<u8>,
    /// The most bytes `tx` takes (`SO_SNDBUF`).
    tx_cap: usize,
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
            window_seq: 0,
            zero_since: None,
            probe_pending: false,
            peer_mss: 536,
            peer_scale: None,
            sack: false,
            congestion: Congestion::new(),
            syn_ns: 0,
            pace_ns: None,
            ack_ns: None,
            ready: 0,
            ranges: Vec::new(),
            recent: 0,
            pending_fin: None,
            children: HashSet::new(),
            tx: VecDeque::new(),
            tx_cap: TX_CAP,
            fin_queued: false,
            fin_sent: false,
            rcv_nxt: 0,
            rx: VecDeque::new(),
            rx_closed: false,
            read_shutdown: false,
            adv_wnd: RX_CAP,
            rto: RTO_INITIAL_NS,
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
        let room = RX_CAP - self.ready;
        if self.peer_scale.is_some() { room } else { room.min(u16::MAX as usize) }
    }

    fn advertise(&mut self) -> u16 {
        // Both standalone and piggybacked ACKs cover the entire readable prefix.
        self.ack_ns = None;
        let shift = if self.peer_scale.is_some() { WINDOW_SCALE } else { 0 };
        let field = (self.window() >> shift).min(u16::MAX as usize);
        self.adv_wnd = field << shift;
        field as u16
    }

    fn next_deadline(&self) -> Option<u64> {
        let mut next = self.deadline;
        if let Some(at) = self.ack_ns {
            next = Some(next.map_or(at, |d| d.min(at)));
        }
        if self.synchronized() && self.snd_wnd != 0 && !self.dead {
            for at in [self.pace_ns, self.congestion.probe_ns, self.congestion.rack_ns].into_iter().flatten() {
                next = Some(next.map_or(at, |d| d.min(at)));
            }
        }
        next
    }

    fn established(&mut self, now: u64, ack: u32, window: u32) {
        self.state = TcpState::Established;
        self.snd_una = ack;
        self.snd_wnd = window;
        self.window_seq = self.rcv_nxt;
        self.congestion.established(self.peer_mss, self.sack, (self.retries == 0).then(|| now.saturating_sub(self.syn_ns)));
        self.rto = self.congestion.rto_ns();
        self.deadline = None;
        self.retries = 0;
    }

    /// Keep a single copy of each byte in the receive ring. Ranges refer to
    /// absolute TCP sequence numbers, so consuming readable data is O(1).
    fn receive(&mut self, seq: u32, data: &[u8], fin: bool, now: u64) {
        let skip = if seq_lt(seq, self.rcv_nxt) { self.rcv_nxt.wrapping_sub(seq) as usize } else { 0 };
        if skip > data.len() {
            return;
        }
        let start = seq.wrapping_add(skip as u32);
        let offset = start.wrapping_sub(self.rcv_nxt) as usize;
        if offset >= self.window() {
            return;
        }
        let mut n = (data.len() - skip).min(self.window() - offset);
        if let Some(end) = self.pending_fin {
            n = n.min((end.wrapping_sub(self.rcv_nxt) as usize).saturating_sub(offset));
        }
        let end = start.wrapping_add(n as u32);
        if fin && skip + n == data.len() && offset + n < self.window() {
            self.pending_fin.get_or_insert(end);
        }
        if n > 0 {
            self.recent = start;
            let at = self.ready + offset;
            let bytes = &data[skip..skip + n];
            if at == self.rx.len() {
                self.rx.extend(bytes);
            } else {
                if at + n > self.rx.len() {
                    self.rx.resize(at + n, 0);
                }
                let (a, b) = self.rx.as_mut_slices();
                let first = n.min(a.len().saturating_sub(at));
                if first != 0 {
                    a[at..at + first].copy_from_slice(&bytes[..first]);
                }
                let second = at.saturating_sub(a.len());
                b[second..second + n - first].copy_from_slice(&bytes[first..]);
            }
            if offset == 0 {
                let mut through = end;
                let mut count = 0;
                for range in &self.ranges {
                    if seq_lt(through, range.start) {
                        break;
                    }
                    if seq_lt(through, range.end) {
                        through = range.end;
                    }
                    count += 1;
                }
                self.ranges.drain(..count);
                if let Some(fin) = self.pending_fin.filter(|&fin| seq_lt(fin, through)) {
                    through = fin;
                }
                self.ready += through.wrapping_sub(self.rcv_nxt) as usize;
                self.rcv_nxt = through;
                if self.read_shutdown {
                    self.rx.drain(..self.ready);
                    self.ready = 0;
                }
            } else {
                let i = self.ranges.partition_point(|r| seq_lt(r.end, start));
                let mut merged = Block { start, end };
                let mut j = i;
                while j < self.ranges.len() && seq_le(self.ranges[j].start, merged.end) {
                    let r = self.ranges[j];
                    if seq_lt(r.start, merged.start) { merged.start = r.start; }
                    if seq_lt(merged.end, r.end) { merged.end = r.end; }
                    j += 1;
                }
                self.ranges.drain(i..j);
                self.ranges.insert(i, merged);
            }
        }
        if self.pending_fin == Some(self.rcv_nxt) {
            self.rx.truncate(self.ready);
            self.ranges.clear();
            self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
            self.rx_closed = true;
            self.state = match self.state {
                TcpState::Established => TcpState::CloseWait,
                TcpState::FinWait1 if self.snd_una == self.snd_nxt => TcpState::TimeWait,
                TcpState::FinWait1 => TcpState::Closing,
                TcpState::FinWait2 => TcpState::TimeWait,
                other => other,
            };
            if self.state == TcpState::TimeWait {
                self.deadline = Some(now + TIME_WAIT_MS * MS);
            }
        }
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
    /// The most bytes `queue` takes (`SO_RCVBUF`).
    queue_cap: usize,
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
    retired: bool,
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

    fn abort(&mut self, error: i32) {
        self.error = error;
        let tcp = self.tcp_mut().unwrap();
        tcp.state = TcpState::Closed;
        tcp.dead = true;
        tcp.deadline = None;
        tcp.ack_ns = None;
        tcp.tx.clear();
    }

    fn events(&self) -> i16 {
        if self.retired || !self.user_open {
            return POLLERR | POLLHUP;
        }
        let mut ev = 0;
        if self.error != 0 {
            ev |= POLLERR;
        }
        match &self.kind {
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
                        if t.ready != 0 || t.rx_closed || t.read_shutdown || t.dead {
                            ev |= POLLIN;
                        }
                        let writable = matches!(t.state, TcpState::Established | TcpState::CloseWait) && !t.fin_queued && t.tx.len() < t.tx_cap;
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

struct Socket {
    data: Mutex<Sock>,
    changed: Condvar,
    recv_ms: AtomicI32,
    send_ms: AtomicI32,
}

// Every lock of the stack is taken through a function that states its rank; a thread takes them
// in rising order. Two sockets are only ever locked together under the table: with its read lock
// always listener first, in any order with its write lock.
impl Socket {
    #[cfg_attr(relax, relax::lock_rank(20))]
    fn lock(&self) -> MutexGuard<'_, Sock> {
        self.data.lock().unwrap()
    }

    /// A second socket, while the caller holds one and the table.
    #[cfg_attr(relax, relax::lock_rank(21))]
    fn lock_nested(&self, _table: &Table) -> MutexGuard<'_, Sock> {
        self.data.lock().unwrap()
    }

    /// The listener of a connection the caller unlinks from the table.
    #[cfg_attr(relax, relax::lock_rank(22))]
    fn lock_parent(&self, _table: &Table) -> MutexGuard<'_, Sock> {
        self.data.lock().unwrap()
    }
}

#[derive(Default)]
struct Table {
    slots: Vec<Option<Arc<Socket>>>,
    free: Vec<u32>,
    connections: HashMap<(Addr, Addr), u32>,
    listeners: HashMap<Addr, u32>,
    /// The UDP sockets bound to an address, one except on the mDNS port: the first gets its unicast
    /// datagrams.
    udp: HashMap<Addr, Vec<u32>>,
    ports: HashMap<(bool, u16), Vec<u32>>,
    next_port: u16,
}

impl Table {
    fn get(&self, id: u32) -> Option<Arc<Socket>> {
        self.slots.get(id as usize)?.clone()
    }

    fn insert(&mut self, data: Sock) -> u32 {
        let id = self.free.pop().unwrap_or_else(|| {
            self.slots.push(None);
            (self.slots.len() - 1) as u32
        });
        if data.local.1 != 0 {
            self.ports.entry((data.is_tcp(), data.local.1)).or_default().push(id);
        }
        self.slots[id as usize] = Some(Arc::new(Socket {
            data: Mutex::new(data), changed: Condvar::new(),
            recv_ms: AtomicI32::new(0), send_ms: AtomicI32::new(0),
        }));
        id
    }

    fn bind(&mut self, id: u32, sock: &mut Sock, (ip, mut port): Addr) -> Result<(), i32> {
        if sock.bound {
            return Err(-EINVAL);
        }
        let tcp = sock.is_tcp();
        if port == 0 {
            for _ in EPHEMERAL_FIRST..=u16::MAX {
                let candidate = self.next_port;
                self.next_port = candidate.checked_add(1).unwrap_or(EPHEMERAL_FIRST);
                if !self.ports.contains_key(&(tcp, candidate)) {
                    port = candidate;
                    break;
                }
            }
            if port == 0 {
                return Err(-EADDRINUSE);
            }
        } else if let Some(owners) = self.ports.get(&(tcp, port)) {
            for &owner in owners {
                let entry = self.get(owner).unwrap();
                let other = entry.lock_nested(self);
                let overlaps = other.local.0 == ip || other.local.0 == [0; 4] || ip == [0; 4];
                if overlaps && other.bound && (tcp || port != crate::dns::MDNS_PORT) && (!tcp || !sock.reuse || other.tcp().is_some_and(|t|
                    t.state == TcpState::Listen || (other.user_open && t.parent.is_none() && t.state == TcpState::Closed))) {
                    return Err(-EADDRINUSE);
                }
            }
        }
        sock.local = (ip, port);
        sock.bound = true;
        self.ports.entry((tcp, port)).or_default().push(id);
        if !tcp {
            self.udp.entry(sock.local).or_default().push(id);
        }
        Ok(())
    }

    fn unlink(&mut self, id: u32, sock: &mut Sock) {
        sock.retired = true;
        let key = (sock.is_tcp(), sock.local.1);
        if let Some(owners) = self.ports.get_mut(&key) {
            owners.retain(|&other| other != id);
            if owners.is_empty() {
                self.ports.remove(&key);
            }
        }
        if let Some(tcp) = sock.tcp() {
            if self.listeners.get(&sock.local) == Some(&id) {
                self.listeners.remove(&sock.local);
            }
            if self.connections.get(&(sock.local, tcp.remote)) == Some(&id) {
                self.connections.remove(&(sock.local, tcp.remote));
            }
            if let Some(parent) = tcp.parent.and_then(|p| self.get(p)) {
                if let Some(listener) = parent.lock_parent(self).tcp_mut() {
                    listener.children.remove(&id);
                    listener.accept_q.retain(|&child| child != id);
                }
            }
        } else if let Some(owners) = self.udp.get_mut(&sock.local) {
            owners.retain(|&other| other != id);
            if owners.is_empty() {
                self.udp.remove(&sock.local);
            }
        }
        self.slots[id as usize] = None;
        self.free.push(id);
    }
}

// One heap entry per armed socket. Updating an ACK deadline never leaves
// stale entries or allocates a new tree node on the packet path.
#[derive(Clone, Copy)]
struct TimerSlot {
    heap: usize,
    ack: usize,
}

#[derive(Default)]
struct Timers {
    heap: Vec<(u64, u32)>,
    // Dense list of just the sockets awaiting the end of the RX burst.
    pending_acks: Vec<u32>,
    positions: Vec<TimerSlot>,
}

impl Timers {
    fn pop_pending_ack(&mut self) -> Option<u32> {
        let id = self.pending_acks.pop()?;
        self.positions[id as usize].ack = usize::MAX;
        Some(id)
    }

    fn swap(&mut self, a: usize, b: usize) {
        self.heap.swap(a, b);
        self.positions[self.heap[a].1 as usize].heap = a;
        self.positions[self.heap[b].1 as usize].heap = b;
    }

    fn set(&mut self, id: u32, tcp: Option<&Tcp>) {
        self.schedule(id, tcp.and_then(Tcp::next_deadline));
        let Some(slot) = self.positions.get_mut(id as usize) else { return };
        if tcp.is_some_and(|t| t.ack_ns.is_some()) {
            if slot.ack == usize::MAX {
                slot.ack = self.pending_acks.len();
                self.pending_acks.push(id);
            }
        } else if slot.ack != usize::MAX {
            let i = std::mem::replace(&mut slot.ack, usize::MAX);
            self.pending_acks.swap_remove(i);
            if let Some(&moved) = self.pending_acks.get(i) {
                self.positions[moved as usize].ack = i;
            }
        }
    }

    fn schedule(&mut self, id: u32, deadline: Option<u64>) {
        let slot = id as usize;
        let mut i = self.positions.get(slot).map_or(usize::MAX, |p| p.heap);
        if let Some(at) = deadline {
            if i == usize::MAX {
                if slot >= self.positions.len() {
                    self.positions.resize(slot + 1, TimerSlot { heap: usize::MAX, ack: usize::MAX });
                }
                i = self.heap.len();
                self.positions[slot].heap = i;
                self.heap.push((at, id));
            } else {
                self.heap[i].0 = at;
            }
        } else if i != usize::MAX {
            self.swap(i, self.heap.len() - 1);
            self.heap.pop();
            self.positions[slot].heap = usize::MAX;
            if i == self.heap.len() { return; }
        } else {
            return;
        }
        while i > 0 && self.heap[i] < self.heap[(i - 1) / 2] {
            self.swap(i, (i - 1) / 2);
            i = (i - 1) / 2;
        }
        while i * 2 + 1 < self.heap.len() {
            let mut j = i * 2 + 1;
            if j + 1 < self.heap.len() && self.heap[j + 1] < self.heap[j] {
                j += 1;
            }
            if self.heap[i] <= self.heap[j] {
                break;
            }
            self.swap(i, j);
            i = j;
        }
    }
}

#[derive(Default)]
struct PollSet {
    generation: AtomicU32,
    waiters: AtomicUsize,
    gate: Mutex<()>,
    #[cfg(test)]
    armed: Condvar,
    changed: Condvar,
}

impl PollSet {
    #[cfg_attr(relax, relax::lock_rank(70))]
    fn gate(&self) -> MutexGuard<'_, ()> {
        self.gate.lock().unwrap()
    }

    fn generation(&self) -> u32 {
        self.generation.load(Ordering::SeqCst) & !POLL_SET
    }

    fn signal(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        if self.waiters.load(Ordering::SeqCst) != 0 {
            let _guard = self.gate();
            self.changed.notify_all();
        }
    }

    fn wait(&self, generation: u32, deadline: Option<Instant>) -> i16 {
        let mut guard = self.gate();
        self.waiters.fetch_add(1, Ordering::SeqCst);
        #[cfg(test)]
        self.armed.notify_one();
        while self.generation() == generation {
            if let Some(at) = deadline {
                let Some(left) = at.checked_duration_since(Instant::now()) else { break };
                guard = self.changed.wait_timeout(guard, left).unwrap().0;
            } else {
                guard = self.changed.wait(guard).unwrap();
            }
        }
        self.waiters.fetch_sub(1, Ordering::SeqCst);
        i16::from(self.generation() != generation)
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
    pending: VecDeque<([u8; 4], FrameBuf)>,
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

    fn queue_pending(&mut self, next_hop: [u8; 4], ipv4_pkt: FrameBuf) {
        if self.pending.len() >= ARP_PENDING_CAP {
            self.pending.pop_front();
        }
        self.pending.push_back((next_hop, ipv4_pkt));
    }

    fn take_pending(&mut self, ip: [u8; 4]) -> Vec<FrameBuf> {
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

struct Link {
    cfg: NetConfig,
    arp: ArpTable,
    wg: Option<WireGuardDevice>,
    wg_rand_counter: u64,
    seed: [u8; 32],
    tx: Vec<Vec<u8>>,
    loopback: VecDeque<FrameBuf>,
    tunnel_rx: VecDeque<Vec<u8>>,
    now: u64,
}

pub struct NetStack {
    table: RwLock<Table>,
    link: Mutex<Link>,
    pool: PacketPool,
    timers: Mutex<Timers>,
    poll: PollSet,
    now_ns: AtomicU64,
    isn_counter: AtomicU64,
    ident: AtomicU32,
    incidents: Mutex<TcpIncidents>,
}

impl NetStack {
    pub fn new(cfg: NetConfig, seed: [u8; 32]) -> Self {
        Self {
            table: RwLock::new(Table { next_port: EPHEMERAL_FIRST, ..Table::default() }),
            link: Mutex::new(Link {
                cfg, seed, arp: ArpTable::new(&cfg), wg: None, wg_rand_counter: 0,
                tx: Vec::new(), loopback: VecDeque::new(), tunnel_rx: VecDeque::new(), now: 0,
            }),
            pool: PacketPool::default(),
            timers: Mutex::new(Timers::default()),
            poll: PollSet::default(),
            now_ns: AtomicU64::new(0),
            isn_counter: AtomicU64::new(0),
            ident: AtomicU32::new(1),
            incidents: Mutex::new(TcpIncidents::default()),
        }
    }

    #[cfg_attr(relax, relax::lock_rank(10))]
    fn read_table(&self) -> RwLockReadGuard<'_, Table> {
        self.table.read().unwrap()
    }

    #[cfg_attr(relax, relax::lock_rank(10))]
    fn write_table(&self) -> RwLockWriteGuard<'_, Table> {
        self.table.write().unwrap()
    }

    #[cfg_attr(relax, relax::lock_rank(30))]
    fn link(&self) -> MutexGuard<'_, Link> {
        self.link.lock().unwrap()
    }

    #[cfg_attr(relax, relax::lock_rank(40))]
    fn timers(&self) -> MutexGuard<'_, Timers> {
        self.timers.lock().unwrap()
    }

    #[cfg_attr(relax, relax::lock_rank(50))]
    fn incidents(&self) -> MutexGuard<'_, TcpIncidents> {
        self.incidents.lock().unwrap()
    }

    pub fn config(&self) -> NetConfig {
        self.link().cfg
    }

    pub fn reconfigure(&self, cfg: NetConfig) {
        let mut link = self.link();
        link.cfg = cfg;
        if cfg.gateway_ip != [0; 4] && cfg.gateway_mac != [0; 6] {
            link.arp.learn(cfg.gateway_ip, cfg.gateway_mac, self.now() / MS);
        }
    }

    /// The link came up, went down (0) or changed speed: live connections send at the new pace.
    pub fn set_link_speed(&self, mbps: u32) {
        self.link().cfg.link_speed_mbps = mbps;
    }

    pub fn install_wireguard(&self, cfg: WgConfig) {
        self.link().wg = Some(WireGuardDevice::new(cfg));
    }

    pub fn remove_wireguard(&self) {
        self.link().wg = None;
    }

    fn now(&self) -> u64 {
        self.now_ns.load(Ordering::Relaxed)
    }

    pub fn advance_clock(&self, ns: u64) {
        self.now_ns.fetch_max(ns, Ordering::Relaxed);
    }

    fn isn(&self) -> u32 {
        let counter = self.isn_counter.fetch_add(1, Ordering::Relaxed);
        let seed = self.link().seed;
        let digest = crate::crypto::sha256(&[&seed[..], &counter.to_le_bytes(), &self.now().to_le_bytes()].concat());
        u32::from_le_bytes(digest[..4].try_into().unwrap())
    }

    fn socket(&self, id: u32) -> Option<Arc<Socket>> {
        self.read_table().get(id)
    }

    fn publish(&self, id: u32, entry: &Socket, sock: &Sock, old: i16) {
        if let Some(tcp) = sock.tcp() {
            self.timers().set(id, Some(tcp));
        }
        if sock.events() & !old != 0 {
            entry.changed.notify_all();
            self.poll.signal();
        }
    }

    pub fn on_rx_frame(&self, frame: &[u8], now_ms: u64, tx_out: &mut Vec<Vec<u8>>) {
        self.receive_frame(frame, now_ms.saturating_mul(MS));
        self.finish_rx_batch();
        self.take_tx(tx_out);
    }

    /// The resident driver uses a nanosecond clock and drains TX once per burst.
    pub fn receive_frame(&self, frame: &[u8], now_ns: u64) {
        self.advance_clock(now_ns);
        self.input(frame);
        self.run_loopback();
    }

    /// Send the trailing ACK of each burst before the driver goes back to sleep.
    pub fn finish_rx_batch(&self) {
        loop {
            let next = self.timers().pop_pending_ack();
            let Some(id) = next else { break };
            let Some(entry) = self.socket(id) else { continue };
            let mut sock = entry.lock();
            let local = sock.local;
            if sock.retired { continue; }
            if let Some(tcp) = sock.tcp_mut().filter(|t| t.ack_ns.is_some()) {
                self.ack(local, tcp);
                self.timers().set(id, Some(tcp));
            }
        }
    }

    /// Legacy millisecond driver. The return value is the delay until the next deadline.
    pub fn poll_timers(&self, now_ms: u64, tx_out: &mut Vec<Vec<u8>>) -> u64 {
        let wait = self.poll_timers_ns(now_ms.saturating_mul(MS));
        self.take_tx(tx_out);
        wait.div_ceil(MS)
    }

    /// Transfers frame ownership to the caller. Use `flush_tx` for buffer reuse.
    pub fn take_tx(&self, out: &mut Vec<Vec<u8>>) {
        out.append(&mut self.link().tx);
    }

    /// Preserve wire order through device backpressure and recycle completed frames.
    pub fn flush_tx(&self, tx: &mut RawTx, retry_bytes: usize, send: impl FnMut(&[u8]) -> i32) -> bool {
        self.take_tx(&mut tx.frames);
        tx.flush_into(retry_bytes, || self.now() / MS, send, |bytes| self.pool.recycle(bytes))
    }

    pub fn take_tcp_incidents(&self) -> TcpIncidents {
        std::mem::take(&mut self.incidents())
    }

    // --- the socket calls ----------------------------------------------------------------------

    #[inline(never)]
    pub fn open(&self, domain: i32, kind: i32, proto: i32) -> i32 {
        if domain != AF_INET {
            return -EAFNOSUPPORT;
        }
        let kind = match (kind, proto) {
            (SOCK_STREAM, 0 | 6) => Kind::Tcp(Box::new(Tcp::new())),
            (SOCK_DGRAM, 0 | 17) => Kind::Udp(Udp { remote: None, queue: VecDeque::new(), queued: 0, queue_cap: UDP_QUEUE_BYTES, broadcast: false, multicast_groups: Vec::new() }),
            (SOCK_STREAM | SOCK_DGRAM, _) => return -EPROTONOSUPPORT,
            _ => return -EINVAL,
        };
        self.write_table().insert(Sock {
            kind, local: ([0; 4], 0), bound: false, reuse: false,
            user_open: true, error: 0, retired: false,
        }) as i32
    }

    pub fn bind(&self, id: u32, ip_be: u32, port: u16) -> i32 {
        let ip = ip_of(ip_be);
        if ip != [0; 4] && !self.link().is_local(ip) {
            return -EADDRNOTAVAIL;
        }
        let mut table = self.write_table();
        let Some(entry) = table.get(id) else { return -EBADF };
        let mut sock = entry.lock();
        table.bind(id, &mut sock, (ip, port)).err().unwrap_or(0)
    }

    pub fn listen(&self, id: u32, backlog: i32) -> i32 {
        let mut table = self.write_table();
        let Some(entry) = table.get(id) else { return -EBADF };
        let mut sock = entry.lock();
        if !sock.is_tcp() {
            return -EOPNOTSUPP;
        }
        if !sock.bound {
            if let Err(e) = table.bind(id, &mut sock, ([0; 4], 0)) { return e; }
        }
        let tcp = sock.tcp_mut().unwrap();
        if !matches!(tcp.state, TcpState::Closed | TcpState::Listen) || tcp.dead {
            return -EINVAL;
        }
        tcp.state = TcpState::Listen;
        tcp.backlog = backlog.max(1) as usize;
        table.listeners.insert(sock.local, id);
        0
    }

    pub fn accept(&self, id: u32, out: &mut (u32, u16)) -> i32 {
        let table = self.read_table();
        let Some(entry) = table.get(id) else { return -EBADF };
        let mut sock = entry.lock();
        let Some(tcp) = sock.tcp_mut() else { return -EBADF };
        if tcp.state != TcpState::Listen { return -EINVAL; }
        while let Some(child) = tcp.accept_q.pop_front() {
            tcp.children.remove(&child);
            let Some(connection) = table.get(child) else { continue };
            let mut socket = connection.lock_nested(&table);
            if socket.tcp().unwrap().dead { continue; }
            socket.user_open = true;
            let tcp = socket.tcp_mut().unwrap();
            tcp.parent = None;
            *out = (ip_be(tcp.remote.0), tcp.remote.1);
            return child as i32;
        }
        -EAGAIN
    }

    /// Returns zero for a completed connection or -EINPROGRESS during a handshake.
    pub fn connect(&self, id: u32, ip_be_: u32, port: u16) -> i32 {
        let remote = (ip_of(ip_be_), port);
        if port == 0 || remote.0 == [0; 4] { return -EINVAL; }
        let mut table = self.write_table();
        let Some(entry) = table.get(id) else { return -EBADF };
        let mut sock = entry.lock();
        if !sock.bound {
            if let Err(e) = table.bind(id, &mut sock, ([0; 4], 0)) { return e; }
        }
        if let Kind::Udp(udp) = &mut sock.kind {
            udp.remote = Some(remote);
            return 0;
        }
        match sock.tcp().unwrap().state {
            TcpState::Closed if !sock.tcp().unwrap().dead => {}
            TcpState::SynSent => return -EALREADY,
            TcpState::Listen | TcpState::Closed => return -EINVAL,
            _ => return -EISCONN,
        }
        let local = (self.link().source_ip(remote.0, sock.local.0), sock.local.1);
        if table.connections.contains_key(&(local, remote)) { return -EADDRINUSE; }
        table.connections.insert((local, remote), id);
        sock.local = local;
        let tcp = sock.tcp_mut().unwrap();
        tcp.state = TcpState::SynSent;
        tcp.remote = remote;
        tcp.iss = self.isn();
        tcp.snd_una = tcp.iss;
        tcp.snd_nxt = tcp.iss.wrapping_add(1);
        tcp.syn_ns = self.now();
        tcp.deadline = Some(tcp.syn_ns + tcp.rto);
        self.syn(local, tcp);
        self.publish(id, &entry, &sock, 0);
        drop(sock);
        drop(table);
        self.run_loopback();
        let mut sock = entry.lock();
        if sock.tcp().unwrap().state == TcpState::Established {
            0
        } else if sock.error != 0 {
            -std::mem::take(&mut sock.error)
        } else {
            -EINPROGRESS
        }
    }

    /// Queue bytes, returning -EAGAIN when the send ring is full.
    pub fn send(&self, id: u32, data: &[u8], dst: Option<(u32, u16)>) -> isize {
        let Some(entry) = self.socket(id) else { return -EBADF as isize };
        let mut sock = entry.lock();
        if !sock.user_open { return -EBADF as isize; }
        if !sock.is_tcp() && !sock.bound {
            drop(sock);
            let mut table = self.write_table();
            sock = entry.lock();
            if !sock.user_open { return -EBADF as isize; }
            if !sock.bound {
                if let Err(e) = table.bind(id, &mut sock, ([0; 4], 0)) { return e as isize; }
            }
        }
        let local = sock.local;
        if let Kind::Udp(udp) = &sock.kind {
            if data.len() > UDP_MAX_PAYLOAD { return -EMSGSIZE as isize; }
            let dst = dst.filter(|d| d.1 != 0).map(|(ip, port)| (ip_of(ip), port)).or(udp.remote);
            let Some(remote) = dst else { return -EDESTADDRREQ as isize };
            let src = self.link().source_ip(remote.0, local.0);
            let frame = self.pool.frame(42).udp((src, local.1), remote, data);
            self.route(frame, src, remote.0, IP_PROTO_UDP);
            drop(sock);
            self.run_loopback();
            return data.len() as isize;
        }
        let old = sock.events();
        let error = sock.error;
        let tcp = sock.tcp().unwrap();
        match tcp.state {
            _ if tcp.dead => {
                sock.error = 0;
                return -(if error != 0 { error } else { EPIPE }) as isize;
            }
            TcpState::SynSent | TcpState::SynRcvd => return -EAGAIN as isize,
            TcpState::Established | TcpState::CloseWait if !tcp.fin_queued => {}
            TcpState::Closed | TcpState::Listen => return -ENOTCONN as isize,
            _ => return -EPIPE as isize,
        }
        let tcp = sock.tcp_mut().unwrap();
        let n = data.len().min(tcp.tx_cap.saturating_sub(tcp.tx.len()));
        if n == 0 {
            return if data.is_empty() { 0 } else { -EAGAIN as isize };
        }
        tcp.tx.extend(&data[..n]);
        self.output(local, tcp, false);
        self.publish(id, &entry, &sock, old);
        drop(sock);
        self.run_loopback();
        n as isize
    }

    /// Copy the readable prefix or one datagram. An empty live socket returns -EAGAIN.
    pub fn recv(&self, id: u32, out: &mut [u8], flags: i32, from: &mut (u32, u16)) -> isize {
        let Some(entry) = self.socket(id) else { return -EBADF as isize };
        let mut sock = entry.lock();
        if !sock.user_open { return -EBADF as isize; }
        let local = sock.local;
        if let Kind::Udp(udp) = &mut sock.kind {
            let Some((addr, datagram)) = udp.queue.front() else { return -EAGAIN as isize };
            let n = out.len().min(datagram.len());
            out[..n].copy_from_slice(&datagram[..n]);
            *from = (ip_be(addr.0), addr.1);
            if flags & MSG_PEEK == 0 {
                udp.queued -= datagram.len().max(1);
                self.pool.recycle(udp.queue.pop_front().unwrap().1);
            }
            return n as isize;
        }
        let error = sock.error;
        let tcp = sock.tcp_mut().unwrap();
        *from = (ip_be(tcp.remote.0), tcp.remote.1);
        if tcp.ready == 0 || out.is_empty() {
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
        let n = out.len().min(tcp.ready);
        let (rx, out) = (&tcp.rx, &mut out[..n]);
        assert!(out.len() <= rx.len());
        copy_ring(rx, 0, out);
        if flags & MSG_PEEK == 0 {
            tcp.rx.drain(..n);
            tcp.ready -= n;
            let window = tcp.window();
            if tcp.synchronized() && (window >= tcp.adv_wnd + WINDOW_UPDATE || (tcp.adv_wnd < MSS && window >= MSS)) {
                self.ack(local, tcp);
                self.timers().set(id, Some(tcp));
                drop(sock);
                self.run_loopback();
            }
        }
        n as isize
    }

    /// Stop reading (0), writing (1), or both (2). FIN follows queued bytes.
    pub fn shutdown(&self, id: u32, how: i32) -> i32 {
        let Some(entry) = self.socket(id) else { return -ENOTCONN };
        let mut sock = entry.lock();
        let old = sock.events();
        let local = sock.local;
        let Some(tcp) = sock.tcp_mut() else { return -ENOTCONN };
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
            self.output(local, tcp, false);
        }
        self.publish(id, &entry, &sock, old);
        drop(sock);
        self.run_loopback();
        0
    }

    /// Release the descriptor. Outstanding data and FIN finish in the background.
    pub fn close(&self, id: u32) -> i32 {
        let mut table = self.write_table();
        let Some(entry) = table.get(id) else { return -EBADF };
        let mut sock = entry.lock();
        if !sock.user_open { return -EBADF; }
        sock.user_open = false;
        let local = sock.local;
        if let Some(tcp) = sock.tcp_mut() {
            match tcp.state {
                TcpState::Listen => {
                    for child in tcp.children.drain() {
                        let Some(connection) = table.get(child) else { continue };
                        let mut data = connection.lock_nested(&table);
                        data.tcp_mut().unwrap().parent = None;
                        self.reset(&mut data, 0);
                        table.unlink(child, &mut data);
                        self.timers().set(child, None);
                    }
                }
                TcpState::Closed | TcpState::SynSent | TcpState::TimeWait => {}
                _ if tcp.ready != 0 => self.reset(&mut sock, 0),
                TcpState::FinWait2 if tcp.deadline.is_none() => {
                    tcp.deadline = Some(self.now() + FIN_WAIT2_MS * MS);
                }
                _ => {
                    tcp.fin_queued = true;
                    self.output(local, tcp, false);
                }
            }
        }
        if sock.tcp().is_none_or(|t| matches!(t.state, TcpState::Closed | TcpState::SynSent | TcpState::TimeWait | TcpState::Listen)) {
            table.unlink(id, &mut sock);
            self.timers().set(id, None);
            entry.changed.notify_all();
            self.poll.signal();
        } else {
            self.publish(id, &entry, &sock, 0);
        }
        drop(sock);
        drop(table);
        self.run_loopback();
        0
    }

    pub fn poll_events(&self, id: u32, want: i16) -> i16 {
        let Some(entry) = self.socket(id) else { return POLLERR | POLLHUP };
        let events = entry.lock().events();
        events & (want | POLLERR | POLLHUP)
    }

    /// The shim passes a high-bit generation ticket for a set of descriptors.
    /// The generation is sampled before scanning to close the check/sleep race.
    pub fn wait(&self, id: u32, want: i16, timeout_ms: i32) -> i16 {
        let deadline = (timeout_ms >= 0).then(|| Instant::now() + Duration::from_millis(timeout_ms as u64));
        if id & POLL_SET != 0 {
            return self.poll.wait(id & !POLL_SET, deadline);
        }
        let Some(entry) = self.socket(id) else { return POLLERR | POLLHUP };
        let mut sock = entry.lock();
        loop {
            let ready = sock.events() & (want | POLLERR | POLLHUP);
            if ready != 0 { return ready; }
            if let Some(at) = deadline {
                let Some(left) = at.checked_duration_since(Instant::now()) else { return 0 };
                sock = entry.changed.wait_timeout(sock, left).unwrap().0;
            } else {
                sock = entry.changed.wait(sock).unwrap();
            }
        }
    }

    pub fn set_opt(&self, id: u32, opt: u32, val: i64) -> i32 {
        if opt == OPT_POLL_GEN { return self.poll.generation() as i32; }
        if opt == OPT_POLL_SIGNAL {
            self.poll.signal();
            return 0;
        }
        let Some(entry) = self.socket(id) else { return -EBADF };
        if matches!(opt, OPT_RCVTIMEO | OPT_SNDTIMEO) {
            let ms = if opt == OPT_RCVTIMEO { &entry.recv_ms } else { &entry.send_ms };
            if val == -1 { return ms.load(Ordering::Relaxed); }
            if !(0..=i32::MAX as i64).contains(&val) { return -EINVAL; }
            ms.store(val as i32, Ordering::Relaxed);
            return 0;
        }
        let mut sock = entry.lock();
        match opt {
            OPT_SNDBUF => {
                let old = sock.events();
                let Some(tcp) = sock.tcp_mut() else { return 0 };
                if val < 0 { return tcp.tx_cap as i32; }
                tcp.tx_cap = (val.min(TX_CAP as i64) as usize).max(TX_MIN);
                self.publish(id, &entry, &sock, old);
                0
            }
            OPT_RCVBUF => {
                let Kind::Udp(udp) = &mut sock.kind else { return if val < 0 { RX_CAP as i32 } else { 0 } };
                if val < 0 { return udp.queue_cap as i32; }
                udp.queue_cap = (val.min(UDP_QUEUE_MAX as i64) as usize).max(UDP_QUEUE_MIN);
                0
            }
            OPT_TYPE => if sock.is_tcp() { SOCK_STREAM } else { SOCK_DGRAM },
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
        let Some(entry) = self.socket(id) else { return -EBADF };
        let sock = entry.lock();
        let addr = if peer == 0 {
            // UDP keeps the original bind for reconnects and sendto. Report
            // the same route-selected address that send_datagram will use.
            Some(match &sock.kind {
                Kind::Udp(Udp { remote: Some((ip, _)), .. }) => (self.link().source_ip(*ip, sock.local.0), sock.local.1),
                _ => sock.local,
            })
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

    /// Includes connections closing in the background.
    pub fn socket_count(&self) -> usize {
        let table = self.read_table();
        table.slots.len() - table.free.len()
    }
}

impl FrameBuf {
    fn udp(mut self, src: Addr, dst: Addr, data: &[u8]) -> Self {
        self.0.extend_from_slice(data);
        let u = &mut self.0[34..];
        u[..2].copy_from_slice(&src.1.to_be_bytes());
        u[2..4].copy_from_slice(&dst.1.to_be_bytes());
        u[4..6].copy_from_slice(&((8 + data.len()) as u16).to_be_bytes());
        let sum = l4_checksum(src.0, dst.0, IP_PROTO_UDP, u);
        u[6..8].copy_from_slice(&if sum == 0 { u16::MAX } else { sum }.to_be_bytes());
        self
    }

    fn ipv4(&mut self, src: [u8; 4], dst: [u8; 4], proto: u8, ident: u16) {
        let total = (self.0.len() - 14) as u16;
        let ip = &mut self.0[14..34];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&total.to_be_bytes());
        ip[4..6].copy_from_slice(&ident.to_be_bytes());
        ip[6] = 0x40;
        ip[8] = 64;
        ip[9] = proto;
        ip[12..16].copy_from_slice(&src);
        ip[16..20].copy_from_slice(&dst);
        let sum = checksum(&[ip]);
        ip[10..12].copy_from_slice(&sum.to_be_bytes());
    }
}

impl Link {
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

    fn emit_eth_ipv4(&mut self, dst_mac: [u8; 6], mut frame: FrameBuf, local: bool) {
        frame.0[..6].copy_from_slice(&dst_mac);
        frame.0[6..12].copy_from_slice(&self.cfg.local_mac);
        frame.0[12..14].copy_from_slice(&[8, 0]);
        if local {
            self.loopback.push_back(frame);
        } else {
            self.tx.push(frame.0);
        }
    }

    fn emit_arp(&mut self, pool: &PacketPool, op: u16, target_mac: [u8; 6], target_ip: [u8; 4]) {
        let mut f = pool.frame(0).0;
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

    fn handle_wg_actions(&mut self, net: &NetStack, actions: Vec<WgAction>, wg_port: u16) {
        for act in actions {
            match act {
                WgAction::SendUdp { dst_ip, dst_port, payload } => {
                    let src = self.cfg.local_ip;
                    let mut frame = net.pool.frame(42).udp((src, wg_port), (dst_ip, dst_port), &payload);
                    frame.ipv4(src, dst_ip, IP_PROTO_UDP, net.ident.fetch_add(1, Ordering::Relaxed) as u16);
                    self.send_ip(net, dst_ip, frame, true);
                }
                WgAction::DeliverInnerIp(packet) => self.tunnel_rx.push_back(packet),
            }
        }
    }

    fn send_ip(&mut self, net: &NetStack, dst: [u8; 4], frame: FrameBuf, bypass_tunnel: bool) {
        if self.is_local(dst) {
            self.emit_eth_ipv4(self.cfg.local_mac, frame, true);
            return;
        }
        // L2 broadcast & multicast stay on the local link (never tunneled into WireGuard).
        if self.is_subnet_broadcast(dst) {
            self.emit_eth_ipv4([0xFF; 6], frame, false);
            return;
        }
        if (dst[0] & 0xF0) == 0xE0 {
            let mcast_mac = [0x01, 0x00, 0x5E, dst[1] & 0x7F, dst[2], dst[3]];
            self.emit_eth_ipv4(mcast_mac, frame, false);
            return;
        }
        // WireGuard tunnel interception (outer WG packets set bypass_tunnel=true to avoid loops).
        if !bypass_tunnel && self.wg.as_ref().is_some_and(|w| w.matches_route(dst)) {
            let now = self.now;
            let utc_ns = Self::current_utc_ns();
            let rand = self.wg_rand64();
            let wg_port = self.wg.as_ref().unwrap().listen_port;
            let actions = self.wg.as_mut().unwrap().encapsulate(&frame.0[14..], now, utc_ns, &rand);
            net.pool.recycle(frame.0);
            self.handle_wg_actions(net, actions, wg_port);
            return;
        }
        // L2 MAC resolution: ARP cache (on-link vs gateway).
        let next_hop = if self.is_on_link(dst) || self.cfg.gateway_ip == [0; 4] {
            dst
        } else {
            self.cfg.gateway_ip
        };
        if let Some(mac) = self.arp.lookup(next_hop, self.now) {
            self.emit_eth_ipv4(mac, frame, false);
        } else if next_hop == self.cfg.gateway_ip && self.cfg.gateway_mac != [0; 6] {
            self.emit_eth_ipv4(self.cfg.gateway_mac, frame, false);
        } else {
            self.arp.queue_pending(next_hop, frame);
            self.emit_arp(&net.pool, 1, [0; 6], next_hop);
        }
    }

    fn input_arp(&mut self, pool: &PacketPool, arp: &[u8]) {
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
            self.emit_eth_ipv4(sender_mac, pkt, false);
        }
        if op == 1 && self.cfg.local_ip != [0; 4] && target_ip == self.cfg.local_ip {
            self.emit_arp(pool, 2, sender_mac, sender_ip);
        }
    }

}

impl NetStack {
    fn route(&self, mut frame: FrameBuf, src: [u8; 4], dst: [u8; 4], proto: u8) {
        frame.ipv4(src, dst, proto, self.ident.fetch_add(1, Ordering::Relaxed) as u16);
        let mut link = self.link();
        link.now = self.now() / MS;
        link.send_ip(self, dst, frame, false);
    }

    fn run_loopback(&self) {
        loop {
            let mut link = self.link();
            if let Some(frame) = link.loopback.pop_front() {
                drop(link);
                self.input(&frame.0);
                self.pool.recycle(frame.0);
            } else if let Some(packet) = link.tunnel_rx.pop_front() {
                drop(link);
                self.input_ipv4(&packet, true);
            } else {
                break;
            }
        }
    }

    fn input(&self, f: &[u8]) {
        if f.len() < 14 {
            return;
        }
        match [f[12], f[13]] {
            [0x08, 0x06] => {
                let mut link = self.link();
                link.now = self.now() / MS;
                link.input_arp(&self.pool, &f[14..]);
            }
            [0x08, 0x00] => self.input_ipv4(&f[14..], false),
            _ => {}
        }
    }

    /// Queues a datagram on one socket, unless its address, groups, peer or queue refuse it.
    fn queue_udp(&self, id: u32, entry: &Socket, from: Addr, dst: [u8; 4], mcast: bool, payload: &[u8]) {
        let mut sock = entry.lock();
        let old = sock.events();
        let ip = sock.local.0;
        let Kind::Udp(udp) = &mut sock.kind else { return };
        if mcast && ip != [0; 4] && ip != dst && !udp.multicast_groups.contains(&dst) { return; }
        if udp.remote.is_some_and(|r| r != from) { return; }
        let size = payload.len().max(1);
        if udp.queued + size > udp.queue_cap { return; }
        let mut data = self.pool.frame(0).0;
        data.extend_from_slice(payload);
        udp.queue.push_back((from, data));
        udp.queued += size;
        self.publish(id, entry, &sock, old);
    }

    fn input_ipv4(&self, ip: &[u8], from_tunnel: bool) {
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
        let mut link = self.link();
        let local = link.is_local(dst);
        match ip[9] {
            IP_PROTO_TCP if local && l4.len() >= 20 => {
                let loopback = link.is_local(src);
                drop(link);
                self.tcp_input(src, dst, l4, loopback);
            }
            IP_PROTO_UDP if l4.len() >= 8 => {
                let bcast = link.is_subnet_broadcast(dst);
                let mcast = dst[0] & 0xf0 == 0xe0;
                if !local && !bcast && !mcast { return; }
                let sport = u16::from_be_bytes([l4[0], l4[1]]);
                let dport = u16::from_be_bytes([l4[2], l4[3]]);
                let len = usize::from(u16::from_be_bytes([l4[4], l4[5]]));
                if len < 8 || len > l4.len() { return; }
                if !from_tunnel && local && link.wg.as_ref().is_some_and(|w| w.listen_port == dport) {
                    let now = self.now() / MS;
                    link.now = now;
                    let rand = link.wg_rand64();
                    let actions = link.wg.as_mut().unwrap().on_udp(src, sport, &l4[8..len], now, Link::current_utc_ns(), &rand);
                    link.handle_wg_actions(self, actions, dport);
                    return;
                }
                drop(link);
                let table = self.read_table();
                let (from, payload) = ((src, sport), &l4[8..len]);
                if mcast && dport == crate::dns::MDNS_PORT {
                    // Every socket on the shared port hears the group.
                    let owners = table.ports.get(&(false, dport)).map_or(&[][..], Vec::as_slice);
                    let shared: Vec<_> = owners.iter().filter_map(|&id| Some((id, table.get(id)?))).collect();
                    drop(table);
                    for (id, entry) in &shared { self.queue_udp(*id, entry, from, dst, mcast, payload); }
                    return;
                }
                let Some(&id) = table.udp.get(&(dst, dport)).or_else(|| table.udp.get(&([0; 4], dport)))
                    .or_else(|| if bcast || mcast { table.ports.get(&(false, dport)) } else { None })
                    .and_then(|owners| owners.first()) else { return };
                let Some(entry) = table.get(id) else { return };
                drop(table);
                self.queue_udp(id, &entry, from, dst, mcast, payload);
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct Options {
    mss: Option<usize>,
    scale: Option<u8>,
    sack: bool,
    blocks: [Block; 4],
    count: usize,
}

impl Options {
    #[cfg_attr(relax, relax::no_panic, relax::no_alloc, relax::no_lock)]
    fn parse(mut bytes: &[u8]) -> Self {
        let mut result = Self { mss: None, scale: None, sack: false, blocks: [Block { start: 0, end: 0 }; 4], count: 0 };
        while let Some(&kind) = bytes.first() {
            if kind == 0 { break; }
            if kind == 1 {
                bytes = &bytes[1..];
                continue;
            }
            let Some(&len) = bytes.get(1) else { break };
            if len < 2 || len as usize > bytes.len() { break; }
            let (opt, rest) = bytes.split_at(len as usize);
            match (kind, len) {
                (2, 4) => result.mss = Some(u16::from_be_bytes([opt[2], opt[3]]) as usize),
                (3, 3) => result.scale = Some(opt[2].min(14)),
                (4, 2) => result.sack = true,
                (5, 10 | 18 | 26 | 34) => {
                    for block in opt[2..].chunks_exact(8) {
                        if result.count >= result.blocks.len() { break; }
                        result.blocks[result.count] = Block {
                            start: u32::from_be_bytes(block[..4].try_into().unwrap()),
                            end: u32::from_be_bytes(block[4..].try_into().unwrap()),
                        };
                        result.count += 1;
                    }
                }
                _ => {}
            }
            bytes = rest;
        }
        result
    }
}

struct Segment<Data> {
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    options: Options,
    data: Data,
}

impl NetStack {
    fn segment(&self, local: Addr, remote: Addr, packet: Segment<Option<(&VecDeque<u8>, usize, usize)>>) {
        let Segment { seq, ack, flags, window, options, data } = packet;
        let mut frame = self.pool.frame(54);
        let f = &mut frame.0;
        if let Some(mss) = options.mss {
            f.extend_from_slice(&[2, 4]);
            f.extend_from_slice(&(mss as u16).to_be_bytes());
            if options.sack {
                f.extend_from_slice(&[4, 2]);
            }
            if let Some(scale) = options.scale {
                f.extend_from_slice(&[1, 3, 3, scale]);
            }
        } else if options.count > 0 {
            f.extend_from_slice(&[1, 1, 5, (2 + 8 * options.count) as u8]);
            for block in &options.blocks[..options.count] {
                f.extend_from_slice(&block.start.to_be_bytes());
                f.extend_from_slice(&block.end.to_be_bytes());
            }
        }
        let header = (f.len() - 34).next_multiple_of(4);
        f.resize(34 + header, 0);
        if let Some((ring, offset, n)) = data {
            f.resize(34 + header + n, 0);
            let out = &mut f[34 + header..];
            assert!(out.len() <= ring.len() && offset <= ring.len() - out.len());
            copy_ring(ring, offset, out);
        }
        let t = &mut f[34..];
        t[..2].copy_from_slice(&local.1.to_be_bytes());
        t[2..4].copy_from_slice(&remote.1.to_be_bytes());
        t[4..8].copy_from_slice(&seq.to_be_bytes());
        t[8..12].copy_from_slice(&ack.to_be_bytes());
        t[12] = (header as u8) << 2;
        t[13] = flags;
        t[14..16].copy_from_slice(&window.to_be_bytes());
        let sum = l4_checksum(local.0, remote.0, IP_PROTO_TCP, t);
        t[16..18].copy_from_slice(&sum.to_be_bytes());
        self.route(frame, local.0, remote.0, IP_PROTO_TCP);
    }

    fn syn(&self, local: Addr, tcp: &mut Tcp) {
        let active = tcp.state == TcpState::SynSent;
        let mss = self.link().mss_for_dst(tcp.remote.0);
        let options = Options {
            mss: Some(mss), scale: (active || tcp.peer_scale.is_some()).then_some(WINDOW_SCALE),
            sack: active || tcp.sack, ..Options::default()
        };
        // RFC 7323: the field in both SYNs is always unscaled.
        tcp.adv_wnd = u16::MAX as usize;
        self.segment(local, tcp.remote, Segment {
            seq: tcp.iss, ack: tcp.rcv_nxt, flags: if active { TCP_SYN } else { TCP_SYN | TCP_ACK },
            window: u16::MAX, options, data: None,
        });
    }

    fn ack(&self, local: Addr, tcp: &mut Tcp) {
        let mut options = Options::default();
        if tcp.sack && !tcp.ranges.is_empty() {
            let recent = tcp.ranges.iter().find(|r| seq_le(r.start, tcp.recent) && seq_lt(tcp.recent, r.end));
            for &range in recent.into_iter().chain(tcp.ranges.iter().rev().filter(|r| Some(*r) != recent)).take(4) {
                options.blocks[options.count] = range;
                options.count += 1;
            }
        }
        self.segment(local, tcp.remote, Segment {
            seq: tcp.snd_nxt, ack: tcp.rcv_nxt, flags: TCP_ACK, window: tcp.advertise(), options, data: None,
        });
    }

    fn data(&self, local: Addr, tcp: &mut Tcp, seq: u32, n: usize, flags: u8) {
        let offset = seq.wrapping_sub(tcp.snd_una) as usize;
        let packet = Segment {
            seq, ack: tcp.rcv_nxt, flags: flags | TCP_ACK, window: tcp.advertise(),
            options: Options::default(), data: (n != 0).then_some((&tcp.tx, offset, n)),
        };
        self.segment(local, tcp.remote, packet);
    }

    fn rst(&self, local: Addr, remote: Addr, seq: u32, ack: Option<u32>) {
        self.segment(local, remote, Segment {
            seq, ack: ack.unwrap_or(0), flags: if ack.is_some() { TCP_RST | TCP_ACK } else { TCP_RST },
            window: 0, options: Options::default(), data: None,
        });
    }

    fn reset(&self, sock: &mut Sock, error: i32) {
        let local = sock.local;
        let tcp = sock.tcp_mut().unwrap();
        if matches!(tcp.state, TcpState::SynRcvd) || tcp.synchronized() {
            self.rst(local, tcp.remote, tcp.snd_nxt, Some(tcp.rcv_nxt));
        }
        sock.abort(error);
    }

    fn retransmit(&self, local: Addr, tcp: &mut Tcp, reason: Loss) {
        if let Some(block) = tcp.congestion.retransmit(self.now(), tcp.snd_nxt, reason) {
            if matches!(reason, Loss::Fast | Loss::Rack) {
                self.incidents().fast_retransmits += 1;
            }
            self.data(local, tcp, block.start, block.len(), 0);
        }
    }

    fn output(&self, local: Addr, tcp: &mut Tcp, probe: bool) {
        if !tcp.synchronized() { return; }
        let now = self.now();
        let mut scheduled = tcp.pace_ns.take();
        if tcp.snd_wnd == 0 {
            if tcp.zero_since.is_none() {
                tcp.zero_since = Some(now);
                self.incidents().zero_windows += 1;
            }
        } else if let Some(at) = tcp.zero_since.take() {
            let mut incidents = self.incidents();
            incidents.reopened += 1;
            incidents.max_zero_ms = incidents.max_zero_ms.max(now.saturating_sub(at) / MS);
            if tcp.probe_pending && !tcp.fin_sent && tcp.sent_data() == 1 {
                tcp.snd_nxt = tcp.snd_una;
                tcp.probe_pending = false;
                incidents.probe_retries += 1;
            }
            if tcp.snd_nxt == tcp.snd_una && !tcp.tx.is_empty() {
                tcp.deadline = None;
                tcp.rto = tcp.congestion.rto_ns();
                tcp.dup_acks = 0;
            }
        }
        let sent = tcp.sent_data();
        let unsent = tcp.tx.len().saturating_sub(sent);
        let mut room = (tcp.snd_wnd as usize).saturating_sub(sent)
            .min(tcp.congestion.cwnd.saturating_sub(tcp.congestion.in_flight));
        // Sender silly-window avoidance (RFC 1122 4.2.3.4): a window that cuts a segment
        // short sends full segments only, and waits for the ACK that is due for the rest.
        if room < unsent && (sent > 0 || room >= tcp.peer_mss) {
            room -= room % tcp.peer_mss;
        }
        if unsent > 0 && !tcp.fin_sent {
            if room == 0 {
                if sent == 0 && tcp.snd_wnd == 0 {
                    tcp.deadline.get_or_insert(now + tcp.rto);
                    if probe {
                        self.data(local, tcp, tcp.snd_una, 1, 0);
                        tcp.snd_nxt = tcp.snd_una.wrapping_add(1);
                        tcp.probe_pending = true;
                        self.incidents().probes += 1;
                    }
                }
                return;
            }
            let (loopback, link_mbps) = {
                let link = self.link();
                (link.is_local(tcp.remote.0), link.cfg.link_speed_mbps)
            };
            if !loopback && now < tcp.congestion.next_tx_ns {
                tcp.pace_ns = Some(tcp.congestion.next_tx_ns);
                return;
            }
            // A fresh flight can leave together. Charge every byte to the
            // send clock so a long transfer keeps its pacing after the burst.
            let burst = if sent == 0 && scheduled.is_none() && !loopback { INITIAL_BURST } else { 1 };
            let bytes = unsent.min(room).min(burst * tcp.peer_mss);
            let mut written = 0;
            while written < bytes {
                let n = (bytes - written).min(tcp.peer_mss);
                let seq = tcp.snd_nxt;
                written += n;
                self.data(local, tcp, seq, n, if written == unsent { TCP_PSH } else { 0 });
                tcp.congestion.sent(seq, n, now, scheduled, link_mbps);
                tcp.snd_nxt = seq.wrapping_add(n as u32);
                scheduled = Some(tcp.congestion.next_tx_ns);
            }
            tcp.deadline.get_or_insert(now + tcp.rto);
            if written < unsent {
                if written < room && !loopback {
                    tcp.pace_ns = scheduled;
                }
                return; // loopback is clocked by its synchronous ACKs
            }
        }
        if tcp.fin_queued && !tcp.fin_sent && !tcp.probe_pending {
            self.data(local, tcp, tcp.snd_nxt, 0, TCP_FIN);
            tcp.snd_nxt = tcp.snd_nxt.wrapping_add(1);
            tcp.fin_sent = true;
            tcp.state = match tcp.state {
                TcpState::Established => TcpState::FinWait1,
                TcpState::CloseWait => TcpState::LastAck,
                other => other,
            };
            tcp.deadline.get_or_insert(now + tcp.rto);
        }
    }
}

impl NetStack {
    #[cfg_attr(relax, relax::requires(t.len() >= 20))]
    fn tcp_input(&self, src: [u8; 4], dst: [u8; 4], t: &[u8], loopback: bool) {
        let remote = (src, u16::from_be_bytes([t[0], t[1]]));
        let local = (dst, u16::from_be_bytes([t[2], t[3]]));
        let off = usize::from(t[12] >> 4) * 4;
        if off < 20 || off > t.len() { return; }
        let packet = Segment {
            seq: u32::from_be_bytes(t[4..8].try_into().unwrap()),
            ack: u32::from_be_bytes(t[8..12].try_into().unwrap()),
            flags: t[13], window: u16::from_be_bytes([t[14], t[15]]),
            options: Options::parse(&t[20..off]), data: &t[off..],
        };
        let table = self.read_table();
        if let Some(&id) = table.connections.get(&(local, remote)) {
            let entry = table.get(id).unwrap();
            drop(table);
            let mut sock = entry.lock();
            if sock.retired { return; }
            let old = sock.events();
            let handshake = sock.tcp().unwrap().state == TcpState::SynRcvd;
            self.tcp_segment(&mut sock, packet, loopback);
            self.publish(id, &entry, &sock, old);
            let tcp = sock.tcp().unwrap();
            let parent = tcp.parent.filter(|_| handshake && tcp.state == TcpState::Established);
            let ended = tcp.state == TcpState::Closed;
            drop(sock);
            if let Some(parent) = parent {
                let table = self.read_table();
                if let Some(listener) = table.get(parent) {
                    let mut data = listener.lock();
                    let old = data.events();
                    if let Some(tcp) = data.tcp_mut().filter(|t| t.children.contains(&id)) {
                        if table.get(id).is_some_and(|s| Arc::ptr_eq(&s, &entry)) {
                            tcp.accept_q.push_back(id);
                            self.publish(parent, &listener, &data, old);
                        }
                    }
                }
            }
            if ended { self.reap(id, &entry); }
            return;
        }
        drop(table);
        let Segment { seq, ack, flags, window, options, data } = packet;
        if flags & TCP_RST != 0 { return; }
        if flags & TCP_ACK != 0 {
            self.rst(local, remote, ack, None);
            return;
        }
        let mut table = self.write_table();
        if table.connections.contains_key(&(local, remote)) { return; }
        let listener = table.listeners.get(&local).or_else(|| table.listeners.get(&([0; 4], local.1))).copied();
        let Some(parent) = listener.filter(|_| flags & TCP_SYN != 0) else {
            drop(table);
            let len = data.len() as u32 + u32::from(flags & TCP_SYN != 0) + u32::from(flags & TCP_FIN != 0);
            self.rst(local, remote, 0, Some(seq.wrapping_add(len)));
            return;
        };
        let entry = table.get(parent).unwrap();
        let mut listener = entry.lock();
        let queue = listener.tcp_mut().unwrap();
        if queue.children.len() >= queue.backlog { return; }
        let mut tcp = Tcp::new();
        tcp.state = TcpState::SynRcvd;
        tcp.remote = remote;
        tcp.iss = self.isn();
        tcp.snd_una = tcp.iss;
        tcp.snd_nxt = tcp.iss.wrapping_add(1);
        tcp.snd_wnd = u32::from(window);
        tcp.peer_mss = options.mss.unwrap_or(536).clamp(64, self.link().mss_for_dst(remote.0));
        tcp.peer_scale = options.scale;
        tcp.sack = options.sack;
        tcp.tx_cap = queue.tx_cap;
        tcp.rcv_nxt = seq.wrapping_add(1);
        tcp.parent = Some(parent);
        tcp.syn_ns = self.now();
        tcp.deadline = Some(tcp.syn_ns + tcp.rto);
        self.syn(local, &mut tcp);
        let deadline = tcp.deadline;
        let id = table.insert(Sock {
            kind: Kind::Tcp(Box::new(tcp)), local, bound: false, reuse: false,
            user_open: false, error: 0, retired: false,
        });
        queue.children.insert(id);
        table.connections.insert((local, remote), id);
        self.timers().schedule(id, deadline);
    }

    fn tcp_segment(&self, sock: &mut Sock, packet: Segment<&[u8]>, loopback: bool) {
        let Segment { seq, ack, flags, window, options, data } = packet;
        let now = self.now();
        let local = sock.local;
        let tcp = sock.tcp_mut().unwrap();
        if tcp.state == TcpState::Closed { return; }
        if tcp.state == TcpState::SynSent {
            let ack_ok = flags & TCP_ACK != 0 && ack == tcp.snd_nxt;
            if flags & TCP_ACK != 0 && !ack_ok {
                if flags & TCP_RST == 0 { self.rst(local, tcp.remote, ack, None); }
                return;
            }
            if flags & TCP_RST != 0 {
                if ack_ok { sock.abort(ECONNREFUSED); }
                return;
            }
            if flags & TCP_SYN == 0 || !ack_ok { return; }
            tcp.rcv_nxt = seq.wrapping_add(1);
            tcp.peer_mss = options.mss.unwrap_or(536).clamp(64, self.link().mss_for_dst(tcp.remote.0));
            tcp.peer_scale = options.scale;
            tcp.sack = options.sack;
            tcp.established(now, ack, u32::from(window));
            self.ack(local, tcp);
            self.output(local, tcp, false);
            return;
        }
        if flags & TCP_RST != 0 {
            if seq == tcp.rcv_nxt {
                sock.abort(ECONNRESET);
            } else if seq.wrapping_sub(tcp.rcv_nxt) < tcp.window() as u32 {
                self.ack(local, tcp);
            }
            return;
        }
        if flags & TCP_SYN != 0 {
            if tcp.state == TcpState::SynRcvd {
                self.syn(local, tcp);
            } else {
                self.ack(local, tcp);
            }
            return;
        }
        if flags & TCP_ACK == 0 { return; }
        // An old duplicate or a segment beyond the receive window must
        // not update the send window or retire outstanding data.
        let len = data.len() as u32 + u32::from(flags & TCP_FIN != 0);
        let room = tcp.window() as u32;
        let in_window = seq.wrapping_sub(tcp.rcv_nxt) < room;
        let overlaps = seq_lt(seq, tcp.rcv_nxt) && tcp.rcv_nxt.wrapping_sub(seq) < len;
        if !(in_window || (room != 0 && overlaps) || (len == 0 && seq == tcp.rcv_nxt)) {
            if tcp.state == TcpState::TimeWait && flags & TCP_FIN != 0 {
                tcp.deadline = Some(now + TIME_WAIT_MS * MS);
            }
            self.ack(local, tcp);
            return;
        }
        let window = u32::from(window) << tcp.peer_scale.unwrap_or(0);
        if tcp.state == TcpState::SynRcvd {
            if ack != tcp.snd_nxt || seq != tcp.rcv_nxt {
                self.rst(local, tcp.remote, ack, None);
                return;
            }
            tcp.established(now, ack, window);
        }
        if seq_lt(tcp.snd_nxt, ack) {
            self.ack(local, tcp);
            return;
        }
        if seq_le(tcp.snd_una, ack) {
            let old = tcp.snd_una;
            let was = tcp.snd_wnd;
            if seq_le(tcp.window_seq, seq) {
                tcp.window_seq = seq;
                tcp.snd_wnd = window;
            } else {
                tcp.snd_wnd = was.saturating_sub(ack.wrapping_sub(old));
            }
            let sacks = if tcp.sack { &options.blocks[..options.count] } else { &[] };
            let acked = tcp.congestion.ack(old, ack, tcp.snd_nxt, sacks, now);
            let mut repair = acked.repair;
            if old != ack {
                let fin_acked = tcp.fin_sent && ack == tcp.snd_nxt;
                let n = ack.wrapping_sub(old) as usize - usize::from(fin_acked);
                tcp.tx.drain(..n);
                tcp.probe_pending = false;
                tcp.snd_una = ack;
                tcp.retries = 0;
                tcp.dup_acks = 0;
                tcp.rto = tcp.congestion.rto_ns();
                tcp.deadline = (tcp.snd_una != tcp.snd_nxt).then_some(now + tcp.rto);
                if fin_acked {
                    tcp.state = match tcp.state {
                        TcpState::FinWait1 => TcpState::FinWait2,
                        TcpState::Closing => TcpState::TimeWait,
                        TcpState::LastAck => TcpState::Closed,
                        other => other,
                    };
                    match tcp.state {
                        TcpState::TimeWait => tcp.deadline = Some(now + TIME_WAIT_MS * MS),
                        TcpState::FinWait2 => tcp.deadline = Some(now + FIN_WAIT2_MS * MS),
                        _ => {}
                    }
                }
            } else if data.is_empty() && flags & TCP_FIN == 0 && tcp.snd_nxt != tcp.snd_una && window != 0 && window == was
                // A duplicate the peer reports (DSACK), one during recovery, or one that SACKs
                // nothing new is no sign of a loss.
                && !acked.dsack && !tcp.congestion.in_recovery() && (!tcp.sack || acked.sacked) {
                tcp.dup_acks = tcp.dup_acks.saturating_add(1);
                repair |= tcp.dup_acks == 3;
            }
            if repair { self.retransmit(local, tcp, Loss::Fast); }
        }
        if !data.is_empty() || flags & TCP_FIN != 0 {
            // Only the first in-order segment of a pair may wait. A hole
            // (including filling one) needs an immediate ACK for recovery.
            let defer = !loopback && flags & (TCP_PSH | TCP_FIN) == 0 && tcp.ack_ns.is_none()
                && seq == tcp.rcv_nxt && tcp.ranges.is_empty() && tcp.pending_fin.is_none();
            if matches!(tcp.state, TcpState::Established | TcpState::FinWait1 | TcpState::FinWait2) {
                tcp.receive(seq, data, flags & TCP_FIN != 0, now);
                if defer && tcp.window() >= MSS && tcp.rcv_nxt == seq.wrapping_add(len) {
                    tcp.ack_ns = Some(now + ACK_DELAY_NS);
                } else {
                    self.ack(local, tcp);
                }
            } else {
                if tcp.state == TcpState::TimeWait && flags & TCP_FIN != 0 {
                    tcp.deadline = Some(now + TIME_WAIT_MS * MS);
                }
                self.ack(local, tcp);
            }
        }
        self.output(local, tcp, false);
    }

    fn reap(&self, id: u32, entry: &Arc<Socket>) {
        let mut table = self.write_table();
        let mut sock = entry.lock();
        if sock.retired || sock.tcp().is_none_or(|t| t.state != TcpState::Closed) { return; }
        let key = (sock.local, sock.tcp().unwrap().remote);
        if table.connections.get(&key) == Some(&id) {
            table.connections.remove(&key);
        }
        if !sock.user_open {
            table.unlink(id, &mut sock);
            self.timers().set(id, None);
        }
    }

    /// Service due sockets and report time until the next deadline, in nanoseconds.
    pub fn poll_timers_ns(&self, now: u64) -> u64 {
        self.advance_clock(now);
        let now = self.now();
        {
            let mut link = self.link();
            if let Some(port) = link.wg.as_ref().map(|w| w.listen_port) {
                link.now = now / MS;
                let rand = link.wg_rand64();
                let actions = link.wg.as_mut().unwrap().poll_timers(now / MS, Link::current_utc_ns(), &rand);
                link.handle_wg_actions(self, actions, port);
            }
        }
        loop {
            let next = self.timers().heap.first().copied();
            let Some((at, id)) = next.filter(|&(at, _)| at <= now) else { break };
            let Some(entry) = self.socket(id) else { continue };
            let mut sock = entry.lock();
            if sock.retired || sock.tcp().and_then(Tcp::next_deadline) != Some(at) { continue; }
            let old = sock.events();
            self.timer(&mut sock, now);
            self.publish(id, &entry, &sock, old);
            let ended = sock.tcp().unwrap().state == TcpState::Closed;
            drop(sock);
            if ended { self.reap(id, &entry); }
        }
        self.run_loopback();
        self.timers().heap.first().map_or(1000 * MS, |(at, _)| at.saturating_sub(now))
    }

    fn timer(&self, sock: &mut Sock, now: u64) {
        let local = sock.local;
        let user_open = sock.user_open;
        let tcp = sock.tcp_mut().unwrap();
        if tcp.ack_ns.is_some_and(|at| at <= now) {
            self.ack(local, tcp);
            return;
        }
        if let Some(deadline) = tcp.deadline.filter(|&d| d <= now) {
            tcp.deadline = None;
            match tcp.state {
                TcpState::TimeWait => tcp.state = TcpState::Closed,
                TcpState::FinWait2 => {
                    if !user_open { self.reset(sock, 0); }
                }
                TcpState::SynSent | TcpState::SynRcvd => {
                    tcp.retries += 1;
                    if tcp.retries > MAX_RETRIES {
                        self.reset(sock, ETIMEDOUT);
                        return;
                    }
                    tcp.rto = (tcp.rto * 2).min(RTO_MAX_NS);
                    tcp.deadline = Some(now + tcp.rto);
                    self.syn(local, tcp);
                }
                _ if tcp.synchronized() => {
                    let closed = tcp.snd_wnd == 0;
                    if !closed {
                        tcp.retries += 1;
                        if tcp.retries > MAX_RETRIES {
                            self.reset(sock, ECONNRESET);
                            return;
                        }
                    }
                    let wait = (tcp.rto + now - deadline) / MS;
                    tcp.rto = (tcp.rto * 2).min(RTO_MAX_NS);
                    tcp.deadline = Some(now + tcp.rto);
                    if closed && tcp.probe_pending {
                        self.data(local, tcp, tcp.snd_una, 1, 0);
                        self.incidents().probes += 1;
                    } else if tcp.sent_data() > 0 {
                        if !closed {
                            let mut incidents = self.incidents();
                            incidents.timeouts += 1;
                            incidents.max_retry_wait_ms = incidents.max_retry_wait_ms.max(wait);
                            incidents.max_outstanding = incidents.max_outstanding.max(tcp.sent_data());
                            tcp.congestion.timeout(now);
                        }
                        self.retransmit(local, tcp, Loss::Timeout);
                    } else if tcp.fin_sent {
                        self.data(local, tcp, tcp.snd_una, 0, TCP_FIN);
                    } else {
                        self.output(local, tcp, true);
                    }
                }
                _ => {}
            }
        } else if tcp.congestion.rack_ns.is_some_and(|t| t <= now) {
            self.retransmit(local, tcp, Loss::Rack);
        } else if tcp.congestion.probe_ns.is_some_and(|t| t <= now) {
            self.retransmit(local, tcp, Loss::Tail);
        } else {
            self.output(local, tcp, false);
        }
    }
}

/// The TCP or UDP checksum with its pseudo-header.
#[cfg_attr(relax, relax::no_panic, relax::no_alloc, relax::no_lock)]
fn l4_checksum(src: [u8; 4], dst: [u8; 4], proto: u8, l4: &[u8]) -> u16 {
    let len = (l4.len() as u16).to_be_bytes();
    checksum(&[&src, &dst, &[0, proto, len[0], len[1]], l4])
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::congestion::RTO_MIN_MS;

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
            let mut clock = self.now * MS;
            loop {
                if from_a.is_empty() && from_b.is_empty() {
                    let wait = a.poll_timers_ns(clock).min(b.poll_timers_ns(clock));
                    a.take_tx(&mut from_a);
                    b.take_tx(&mut from_b);
                    if from_a.is_empty() && from_b.is_empty() {
                        clock += wait;
                        if clock >= (self.now + 10) * MS { break; }
                        continue;
                    }
                }
                let mut next_a = Vec::new();
                let mut next_b = Vec::new();
                for f in from_a.drain(..) {
                    self.sent += 1;
                    if lose(self.sent, &f) {
                        self.lost += 1;
                    } else {
                        b.receive_frame(&f, clock);
                    }
                }
                b.finish_rx_batch();
                b.take_tx(&mut next_b);
                for f in from_b.drain(..) {
                    self.sent += 1;
                    if lose(self.sent, &f) {
                        self.lost += 1;
                    } else {
                        a.receive_frame(&f, clock);
                    }
                }
                a.finish_rx_batch();
                a.take_tx(&mut next_a);
                from_a = next_a;
                from_b = next_b;
            }
            self.now += 10;
            a.advance_clock(self.now * MS);
            b.advance_clock(self.now * MS);
        }
    }

    fn addr(ip: [u8; 4]) -> u32 {
        ip_be(ip)
    }

    fn is_syn(f: &[u8]) -> bool {
        f.len() >= 54 && f[23] == IP_PROTO_TCP && f[47] & TCP_SYN != 0
    }

    fn has_payload(f: &[u8]) -> bool {
        f.len() >= 54 && f[23] == IP_PROTO_TCP && f.len() > 34 + usize::from(f[46] >> 4) * 4
    }

    fn connected() -> (NetStack, u32, NetStack, u32, Wire) {
        let (a, b) = stacks();
        let mut wire = Wire { now: 0, sent: 0, lost: 0 };
        let listener = b.open(2, 1, 0) as u32;
        assert_eq!(b.bind(listener, 0, 7000), 0);
        assert_eq!(b.listen(listener, 1), 0);
        let client = a.open(2, 1, 0) as u32;
        assert_eq!(a.connect(client, addr(b.config().local_ip), 7000), -EINPROGRESS);
        wire.round(&a, &b, &mut |_, _| false);
        let server = b.accept(listener, &mut (0, 0));
        assert!(server >= 0);
        (a, client, b, server as u32, wire)
    }

    #[test]
    fn reassembly_merges_overlaps_across_wrap_and_delays_fin() {
        let mut tcp = Tcp::new();
        tcp.state = TcpState::Established;
        tcp.rcv_nxt = u32::MAX - 3;
        let start = tcp.rcv_nxt;
        tcp.receive(start.wrapping_add(6), b"ghij", true, 0);
        tcp.receive(start.wrapping_add(3), b"defg", false, 1);
        tcp.receive(start.wrapping_add(4), b"ef", false, 2);
        assert_eq!(tcp.ranges.len(), 1);
        assert_eq!(tcp.ready, 0);
        assert!(!tcp.rx_closed);
        tcp.receive(start, b"abcd", false, 3);
        assert!(tcp.rx_closed);
        assert_eq!(tcp.state, TcpState::CloseWait);
        assert_eq!(tcp.ready, 10);
        assert_eq!(tcp.rcv_nxt, start.wrapping_add(11));
        assert_eq!(tcp.rx.make_contiguous(), b"abcdefghij");
    }

    #[test]
    fn newreno_backoff_and_partial_sack_preserve_sequence_space() {
        let mut cc = Congestion::new();
        cc.established(MSS, false, Some(1_200_000));
        assert_eq!((cc.srtt_us, cc.rttvar_us), (1200, 600));
        cc.sent(0, 1000, 0, None, 0);
        cc.sent(1000, 500, MS, None, 0);
        cc.ack(0, 0, 1500, &[Block { start: 500, end: 1250 }], 2 * MS);
        assert_eq!(cc.in_flight, 750);
        let head = cc.retransmit(3 * MS, 1500, Loss::Fast).unwrap();
        assert_eq!(head, Block { start: 0, end: 500 });
        assert!(cc.cwnd < 10 * MSS);
        assert!(cc.ack(0, 1250, 1500, &[], 4 * MS).repair);
        assert_eq!(cc.in_flight, 250);
        let tail = cc.retransmit(4 * MS, 1500, Loss::Fast).unwrap();
        assert_eq!(tail, Block { start: 1250, end: 1500 });
        cc.timeout(5 * MS);
        assert_eq!(cc.cwnd, MSS);
        assert_eq!(cc.ssthresh, 2 * MSS);
    }

    #[test]
    fn timeout_options_are_per_socket_and_reset_on_slot_reuse() {
        let (a, _) = stacks();
        let first = a.open(2, 1, 0) as u32;
        let other = a.open(2, 2, 0) as u32;
        assert_eq!(a.set_opt(first, OPT_RCVTIMEO, 23), 0);
        assert_eq!(a.set_opt(first, OPT_SNDTIMEO, 41), 0);
        assert_eq!(a.set_opt(first, OPT_RCVTIMEO, -1), 23);
        assert_eq!(a.set_opt(first, OPT_SNDTIMEO, -1), 41);
        assert_eq!(a.set_opt(other, OPT_RCVTIMEO, -1), 0);
        assert_eq!(a.close(first), 0);
        assert_eq!(a.open(2, 2, 0) as u32, first);
        assert_eq!(a.set_opt(first, OPT_TYPE, 0), SOCK_DGRAM);
        assert_eq!(a.set_opt(first, OPT_SNDTIMEO, -1), 0);
    }

    #[test]
    fn scaling_negotiates_both_directions_and_never_promises_a_partial_quantum() {
        let (a, client, b, server, mut wire) = connected();
        let entry = b.socket(server).unwrap();
        {
            let sock = entry.data.lock().unwrap();
            let tcp = sock.tcp().unwrap();
            assert_eq!(tcp.peer_scale, Some(6));
            assert_eq!(tcp.snd_wnd as usize, RX_CAP);
            assert!(tcp.sack);
        }
        let bytes = vec![3; 128 << 10];
        assert_eq!(a.send(client, &bytes, None), bytes.len() as isize);
        wire.round(&a, &b, &mut |_, _| false);
        assert_eq!(a.socket(client).unwrap().data.lock().unwrap().tcp().unwrap().snd_wnd as usize, RX_CAP - bytes.len());
        assert_eq!(b.recv(server, &mut vec![0; bytes.len()], 0, &mut (0, 0)), bytes.len() as isize);
        let mut tcp = Tcp::new();
        assert_eq!(tcp.advertise(), u16::MAX);
        tcp.peer_scale = Some(0);
        tcp.ready = RX_CAP - 63;
        assert_eq!(tcp.advertise(), 0);
        tcp.ready -= 1;
        assert_eq!(tcp.advertise(), 1);
        assert_eq!(Options::parse(&[3, 3, 20]).scale, Some(14));
    }

    fn paced_frames(a: &NetStack, client: u32, bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        assert_eq!(a.send(client, bytes, None), bytes.len() as isize);
        a.take_tx(&mut out);
        assert_eq!(out.len(), bytes.len().div_ceil(MSS).min(INITIAL_BURST));
        while out.len() < bytes.len().div_ceil(MSS) {
            let delay = a.poll_timers_ns(a.now());
            assert!(delay > 0 && delay < MS);
            let before = out.len();
            a.poll_timers_ns(a.now() + delay);
            a.take_tx(&mut out);
            assert_eq!(out.len(), before + 1);
        }
        out
    }

    #[test]
    fn initial_burst_and_cumulative_acks_at_pairs_batch_end_and_push() {
        let (a, client, b, _, _) = connected();
        let start = a.now();
        let frames = paced_frames(&a, client, &[1; 8 * MSS]);
        assert!(a.now() - start < MS);
        let first = u32::from_be_bytes(frames[0][38..42].try_into().unwrap());
        let mut acks = Vec::new();
        for (i, frame) in frames.iter().enumerate() {
            b.receive_frame(frame, a.now());
            b.take_tx(&mut acks);
            assert_eq!(acks.len(), [0, 1, 1, 2, 2, 3, 4, 5][i]);
            if i == 4 {
                b.finish_rx_batch();
                b.take_tx(&mut acks);
                assert_eq!(acks.len(), 3);
            }
        }
        b.finish_rx_batch();
        b.take_tx(&mut acks);
        assert_eq!(acks.len(), 5);
        for (ack, count) in acks.iter().zip([2, 4, 5, 7, 8]) {
            assert_eq!(ack[47], TCP_ACK);
            assert_eq!(ack[42..46], first.wrapping_add((count * MSS) as u32).to_be_bytes());
        }
    }

    #[test]
    fn delayed_ack_timer_and_piggyback_cancel_each_other() {
        let (a, client, b, server, _) = connected();
        let frames = paced_frames(&a, client, &[2; 3 * MSS]);
        let now = a.now();
        b.receive_frame(&frames[0], now);
        assert_eq!(b.poll_timers_ns(now), 25 * MS);
        assert_eq!(b.poll_timers_ns(now + ACK_DELAY_NS - 1), 1);
        let mut out = Vec::new();
        b.take_tx(&mut out);
        assert!(out.is_empty());
        b.poll_timers_ns(now + ACK_DELAY_NS);
        b.take_tx(&mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0][42..46], frames[1][38..42]);
        b.receive_frame(&frames[1], b.now());
        assert_eq!(b.send(server, b"reply", None), 5);
        b.finish_rx_batch();
        b.take_tx(&mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1][42..46], frames[2][38..42]);
        assert_eq!(&out[1][54..], b"reply");
        assert!(b.timers.lock().unwrap().pending_acks.is_empty());
    }

    #[test]
    fn jitter_does_not_collapse_the_congestion_window() {
        let (a, client, b, _, _) = connected();
        let now = a.now();
        let frames = paced_frames(&a, client, b"request");
        b.receive_frame(&frames[0], now);
        let mut acks = Vec::new();
        b.take_tx(&mut acks);
        assert_eq!(acks.len(), 1);
        // The tail probe can fire, but the original RTO remains at 100 ms.
        assert_eq!(a.poll_timers_ns(now + 25 * MS), 75 * MS);
        assert_eq!(a.take_tcp_incidents(), TcpIncidents::default());
        a.receive_frame(&acks[0], a.now());
        let entry = a.socket(client).unwrap();
        let sock = entry.data.lock().unwrap();
        let tcp = sock.tcp().unwrap();
        assert_eq!(tcp.congestion.in_flight, 0);
        assert!(tcp.congestion.cwnd >= 10 * MSS);
    }

    #[test]
    fn third_duplicate_ack_retransmits_without_waiting_for_a_timer() {
        let (a, client, b, _, _) = connected();
        let frames = paced_frames(&a, client, &[0; 5 * MSS]);
        let mut acks = Vec::new();
        // The second segment is lost: each later one brings a duplicate SACKing one more.
        for frame in [&frames[0], &frames[2], &frames[3], &frames[4]] {
            b.receive_frame(frame, a.now());
            b.finish_rx_batch();
            b.take_tx(&mut acks);
        }
        assert_eq!(acks.len(), 4);
        let mut retry = Vec::new();
        a.receive_frame(&acks[0], a.now());
        for duplicate in 1..=3 {
            a.receive_frame(&acks[duplicate], a.now());
            a.take_tx(&mut retry);
            assert_eq!(retry.len(), usize::from(duplicate == 3));
        }
        assert_eq!(retry[0][38..42], frames[1][38..42]);
        let t = a.take_tcp_incidents();
        assert_eq!((t.fast_retransmits, t.timeouts), (1, 0));
    }

    #[test]
    fn sack_reports_the_recent_range_and_rack_repairs_the_hole() {
        let (a, client, b, server, _) = connected();
        let bytes: Vec<u8> = (0..3 * MSS).map(|i| (i / MSS) as u8).collect();
        let frames = paced_frames(&a, client, &bytes);
        let mut acks = Vec::new();
        for index in [0, 2] {
            b.receive_frame(&frames[index], a.now());
            b.finish_rx_batch();
            b.take_tx(&mut acks);
        }
        let sack = Options::parse(&acks[1][54..]);
        assert_eq!(sack.count, 1);
        assert_eq!(sack.blocks[0].len(), MSS);
        assert_eq!(sack.blocks[0].start.to_be_bytes(), frames[2][38..42]);
        for ack in acks {
            a.receive_frame(&ack, a.now());
        }
        let mut output = vec![0; bytes.len()];
        assert_eq!(b.recv(server, &mut output, MSG_PEEK, &mut (0, 0)), MSS as isize);
        let mut retry = Vec::new();
        let delay = a.poll_timers_ns(a.now());
        a.take_tx(&mut retry);
        if retry.is_empty() {
            assert!(delay < 10 * MS);
            a.poll_timers_ns(a.now() + delay);
            a.take_tx(&mut retry);
        }
        a.poll_timers_ns(a.now() + MS);
        a.take_tx(&mut retry);
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0][38..42], frames[1][38..42]);
        b.receive_frame(&retry[0], a.now());
        assert_eq!(b.recv(server, &mut output, 0, &mut (0, 0)), bytes.len() as isize);
        assert_eq!(output, bytes);
    }

    #[test]
    fn tail_loss_probe_recovers_four_packet_write_before_rto() {
        let (a, client, b, server, _) = connected();
        let bytes = [0x51; 5166];
        let frames = paced_frames(&a, client, &bytes);
        let lost_at = a.now();
        for frame in &frames[..3] {
            b.receive_frame(frame, a.now());
            b.finish_rx_batch();
            let mut acks = Vec::new();
            b.take_tx(&mut acks);
            for ack in acks {
                a.receive_frame(&ack, a.now());
            }
        }
        let delay = a.poll_timers_ns(lost_at);
        assert_eq!(delay, 10 * MS);
        a.poll_timers_ns(lost_at + delay);
        let mut retry = Vec::new();
        a.take_tx(&mut retry);
        assert_eq!(retry.len(), 1);
        assert_eq!(&retry[0][54..], &frames[3][54..]);
        b.receive_frame(&retry[0], a.now());
        let mut out = [0; 5166];
        assert_eq!(b.recv(server, &mut out, 0, &mut (0, 0)), bytes.len() as isize);
        assert_eq!(out, bytes);
        assert_eq!(a.take_tcp_incidents(), TcpIncidents::default());
        eprintln!("tail loss recovered in {} us (virtual clock)", (a.now() - lost_at) / 1000);
    }

    #[test]
    fn pacing_and_recycled_frames_under_sustained_ack_clock() {
        let (a, client, b, server, _) = connected();
        let mut tx = RawTx::default();
        let mut rx = RawTx::default();
        let payload = vec![42; 45 * MSS];
        let mut read = [0; MSS];
        let mut frames = 0;
        for pass in 0..3 {
            let allocations = || a.pool.allocations.load(Ordering::Relaxed) + b.pool.allocations.load(Ordering::Relaxed);
            let before = allocations();
            let start = a.now();
            assert_eq!(a.send(client, &payload, None), payload.len() as isize);
            let mut delivered = 0;
            while delivered < 45 {
                let mut sent = 0;
                assert!(a.flush_tx(&mut tx, 1 << 20, |f| {
                    sent += 1;
                    b.receive_frame(f, a.now());
                    0
                }));
                assert_eq!(sent, if delivered == 0 { 4 } else { 1 });
                delivered += sent;
                frames += sent;
                b.finish_rx_batch();
                for _ in 0..sent {
                    assert_eq!(b.recv(server, &mut read, 0, &mut (0, 0)), MSS as isize);
                    assert_eq!(read, [42; MSS]);
                }
                assert!(b.flush_tx(&mut rx, 1 << 20, |f| {
                    a.receive_frame(f, a.now());
                    0
                }));
                if delivered < 45 {
                    let wait = a.poll_timers_ns(a.now());
                    assert!(wait > 0 && wait < MS);
                    a.poll_timers_ns(a.now() + wait);
                }
            }
            assert!(a.now() - start > 50_000);
            if pass != 0 { assert_eq!(allocations(), before); }
            eprintln!("45 segments in {} ns, {} new frame buffers", a.now() - start, allocations() - before);
            a.advance_clock(a.now() + MS);
        }
        assert_eq!(frames, 135);
        assert_eq!(a.take_tcp_incidents(), TcpIncidents::default());
    }

    #[test]
    fn coarse_wakeups_keep_the_send_clock_without_an_unbounded_burst() {
        let (a, client, b, _, _) = connected();
        let data = vec![1; MSS * 45];
        let start = a.now();
        assert_eq!(a.send(client, &data, None), data.len() as isize);
        let mut frames = Vec::new();
        let mut acks = Vec::new();
        let mut delivered = 0;
        for tick in 0..=12 {
            a.poll_timers_ns(start + tick * 50_000);
            a.take_tx(&mut frames);
            assert!(frames.len() <= 5);
            delivered += frames.len();
            for frame in frames.drain(..) {
                b.receive_frame(&frame, a.now());
            }
            b.finish_rx_batch();
            b.take_tx(&mut acks);
            for ack in acks.drain(..) {
                a.receive_frame(&ack, a.now());
            }
        }
        assert_eq!(delivered, 45);
        assert_eq!(a.take_tcp_incidents(), TcpIncidents::default());
    }

    #[test]
    fn a_segment_is_paced_no_faster_than_its_frame_time_on_the_link() {
        // (Mbit/s, ns for 1460 bytes and 78 of framing): 0 is a device that has not said, taken
        // as 1 GbE; 100 Mbit/s is the Rigol's GMAC, 1 GbE the M4's, then 2.5 and 10 GbE.
        for (mbps, ns) in [(0, 12_304), (100, 123_040), (1000, 12_304), (2500, 4_922), (10_000, 1_231)] {
            let mut cc = Congestion::new();
            // A 1 us RTT puts the window's clock (80 ns a segment) below every frame time.
            cc.established(MSS, true, Some(1000));
            cc.sent(0, MSS, MS, None, mbps);
            assert_eq!(cc.next_tx_ns - MS, ns, "{mbps} Mbit/s");
            cc.sent(MSS as u32, MSS, MS, Some(cc.next_tx_ns), mbps);
            assert_eq!(cc.next_tx_ns - MS, 2 * ns, "{mbps} Mbit/s");
        }
    }

    #[test]
    fn a_link_speed_change_paces_live_connections() {
        let (a, client, _b, _, _) = connected();
        assert_eq!(a.config().link_speed_mbps, 0);
        // The link comes up at 100 Mbit/s after the connection was made.
        a.set_link_speed(100);
        assert_eq!(a.config().link_speed_mbps, 100);
        assert_eq!(a.send(client, &[1; 6 * MSS], None), 6 * MSS as isize);
        let mut out = Vec::new();
        a.take_tx(&mut out);
        assert_eq!(out.len(), INITIAL_BURST);
        let start = a.now();
        assert_eq!(a.poll_timers_ns(start), 4 * 123_040);
        // The PHY renegotiates 1 GbE mid-transfer: the next segment is charged a tenth.
        a.set_link_speed(1000);
        a.poll_timers_ns(start + 4 * 123_040);
        a.take_tx(&mut out);
        assert_eq!(out.len(), 5);
        assert_eq!(a.poll_timers_ns(a.now()), 12_304);
    }

    #[test]
    fn multi_socket_wait_wakes_for_either_descriptor() {
        let (stack, _) = stacks();
        let sockets = [stack.open(2, 2, 0) as u32, stack.open(2, 2, 0) as u32];
        for (i, &id) in sockets.iter().enumerate() {
            assert_eq!(stack.bind(id, 0, 4000 + i as u16), 0);
        }
        let stress = std::env::var_os("MAKEPAD_NET_STRESS").is_some();
        let mut times = Vec::new();
        for i in 0..if stress { 128 } else { 2 } {
            let ticket = stack.set_opt(0, OPT_POLL_GEN, 0) as u32 | POLL_SET;
            for id in sockets { assert_eq!(stack.poll_events(id, POLLIN), 0); }
            let target = i % 2;
            let latency = std::thread::scope(|scope| {
                let waiter = scope.spawn(|| {
                    assert_eq!(stack.wait(ticket, 0, 1000), 1);
                    for (j, &id) in sockets.iter().enumerate() {
                        assert_eq!(stack.poll_events(id, POLLIN), if j == target { POLLIN } else { 0 });
                    }
                    Instant::now()
                });
                let mut gate = stack.poll.gate.lock().unwrap();
                while stack.poll.waiters.load(Ordering::SeqCst) == 0 {
                    let (guard, result) = stack.poll.armed.wait_timeout(gate, Duration::from_secs(1)).unwrap();
                    assert!(!result.timed_out());
                    gate = guard;
                }
                drop(gate);
                let sent = Instant::now();
                let dst = (addr([127, 0, 0, 1]), 4000 + target as u16);
                assert_eq!(stack.send(sockets[1 - target], b"x", Some(dst)), 1);
                waiter.join().unwrap().duration_since(sent)
            });
            times.push(latency.as_nanos());
            assert_eq!(stack.recv(sockets[target], &mut [0], 0, &mut (0, 0)), 1);
        }
        times.sort_unstable();
        if stress {
            eprintln!("two sockets wake ns p50={} p95={} max={}", times[64], times[121], times[127]);
            assert!(times[121] < 1_000_000);
        }
        // A change outside the stack wakes the set's waiter, and only after the ticket.
        let ticket = stack.set_opt(0, OPT_POLL_GEN, 0) as u32 | POLL_SET;
        assert_eq!(stack.set_opt(0, OPT_POLL_SIGNAL, 0), 0);
        assert_eq!(stack.wait(ticket, 0, 0), 1);
        let ticket = stack.set_opt(0, OPT_POLL_GEN, 0) as u32 | POLL_SET;
        assert_eq!(stack.wait(ticket, 0, 0), 0);
    }

    #[test]
    fn sustained_loopback_transfer() {
        let (net, _) = stacks();
        let listener = net.open(2, 1, 0) as u32;
        assert_eq!(net.bind(listener, 0, 7100), 0);
        assert_eq!(net.listen(listener, 1), 0);
        let client = net.open(2, 1, 0) as u32;
        assert_eq!(net.connect(client, addr([127, 0, 0, 1]), 7100), 0);
        let server = net.accept(listener, &mut (0, 0)) as u32;
        let payload = vec![33; 128 << 10];
        let mut out = vec![0; payload.len()];
        let mut transfer = || {
            assert_eq!(net.send(client, &payload, None), payload.len() as isize);
            assert_eq!(net.recv(server, &mut out, 0, &mut (0, 0)), payload.len() as isize);
            assert_eq!(payload, out);
        };
        transfer();
        let buffers = net.pool.allocations.load(Ordering::Relaxed);
        let rounds = if std::env::var_os("MAKEPAD_NET_STRESS").is_some() { 512 } else { 2 };
        let start = Instant::now();
        for _ in 0..rounds { transfer(); }
        let elapsed = start.elapsed().as_nanos();
        assert_eq!(buffers, net.pool.allocations.load(Ordering::Relaxed));
        eprintln!("loopback {} bytes, {} ns, {} Mbit/s", rounds * payload.len(), elapsed,
            (rounds * payload.len() * 8000) as u128 / elapsed.max(1));
    }

    #[test]
    fn checksum_handles_odd_parts_and_carries() {
        let bytes: Vec<_> = (0..1515).map(|n| (n * 113) as u8).collect();
        let mut sum = 0u32;
        for pair in bytes.chunks(2) {
            sum += u32::from(u16::from_be_bytes([pair[0], pair.get(1).copied().unwrap_or(0)]));
            sum = (sum & 65535) + (sum >> 16);
        }
        for i in [0, 1, 3, 7, 8, 77, 1514, 1515] {
            assert_eq!(checksum(&[&bytes[..i], &[], &bytes[i..]]), !(sum as u16));
        }
    }

    fn fill_window(a: &NetStack, client: u32, b: &NetStack, wire: &mut Wire, bytes: &[u8]) {
        // Leave an exact multiple of the scale quantum for the final
        // short segment. A scaled zero may otherwise mean 1..63 bytes free.
        let first = RX_CAP % MSS - (1 << WINDOW_SCALE);
        assert_eq!(a.send(client, &bytes[..first], None), first as isize);
        wire.round(a, b, &mut |_, _| false);
        assert_eq!(a.send(client, &bytes[first..], None), (bytes.len() - first) as isize);
        // The window takes about 17 ms at 1 GbE: rounds until it is shut.
        let shut = || a.socket(client).unwrap().data.lock().unwrap().tcp().unwrap().zero_since.is_some();
        for _ in 0..4 {
            wire.round(a, b, &mut |_, _| false);
            if shut() { return; }
        }
        panic!("the receive window never closed");
    }

    #[test]
    fn rejected_probe_is_sent_again_as_soon_as_the_window_reopens() {
        let (a, client, b, server, mut wire) = connected();
        let mut data = vec![1; RX_CAP + 1];
        data[RX_CAP] = 2;
        fill_window(&a, client, &b, &mut wire, &data);
        let zero_at = a.socket(client).unwrap().data.lock().unwrap().tcp().unwrap().zero_since.unwrap();
        wire.now += RTO_MIN_MS;
        wire.round(&a, &b, &mut |_, _| false); // the full receiver rejects the one-byte probe
        let mut bytes = vec![0; RX_CAP];
        assert_eq!(b.recv(server, &mut bytes, 0, &mut (0, 0)), RX_CAP as isize);
        assert_eq!(bytes, data[..RX_CAP]);
        wire.round(&a, &b, &mut |_, _| false); // just the window update, no second timeout
        assert_eq!(b.recv(server, &mut bytes, 0, &mut (0, 0)), 1);
        assert_eq!(bytes[0], 2);
        let t = a.take_tcp_incidents();
        assert_eq!((t.zero_windows, t.reopened, t.probes, t.probe_retries), (1, 1, 1, 1));
        assert_eq!(t.timeouts, 0);
        assert_eq!(t.max_zero_ms, (wire.now * MS - 10 * MS - zero_at) / MS);
    }

    #[test]
    fn accepted_probe_never_replays_when_the_window_update_was_lost() {
        let (a, client, b, server, mut wire) = connected();
        let mut bytes = vec![0; RX_CAP + 1];
        fill_window(&a, client, &b, &mut wire, &bytes);
        assert_eq!(b.recv(server, &mut bytes, 0, &mut (0, 0)), RX_CAP as isize);
        b.take_tx(&mut Vec::new()); // lose the window update
        wire.now += RTO_MIN_MS;
        let mut segments = 0;
        wire.round(&a, &b, &mut |_, frame| {
            segments += usize::from(has_payload(frame));
            false
        });
        assert_eq!(segments, 1);
        assert_eq!(b.recv(server, &mut bytes, 0, &mut (0, 0)), 1);
        let t = a.take_tcp_incidents();
        assert_eq!((t.reopened, t.probes, t.probe_retries), (1, 1, 0));
    }

    #[test]
    fn reopened_window_starts_a_fresh_data_timeout() {
        let (a, client, b, server, mut wire) = connected();
        let mut bytes = vec![0; RX_CAP + 1];
        fill_window(&a, client, &b, &mut wire, &bytes);
        assert_eq!(b.recv(server, &mut bytes, 0, &mut (0, 0)), RX_CAP as isize);
        wire.now += RTO_MIN_MS - 10;
        let reopened = wire.now;
        wire.round(&a, &b, &mut |_, frame| has_payload(frame));
        assert_eq!(wire.lost, 1);
        wire.round(&a, &b, &mut |_, frame| has_payload(frame)); // lose the tail probe too
        assert_eq!(wire.lost, 2);
        assert_eq!(a.take_tcp_incidents().timeouts, 0);
        assert_eq!(b.recv(server, &mut bytes, 0, &mut (0, 0)), -EAGAIN as isize);
        wire.now = reopened + RTO_MIN_MS + 6;
        wire.round(&a, &b, &mut |_, _| false);
        assert_eq!(b.recv(server, &mut bytes, 0, &mut (0, 0)), 1);
        let t = a.take_tcp_incidents();
        assert_eq!((t.timeouts, t.fast_retransmits, t.probes), (1, 0, 0));
        assert_eq!((t.max_retry_wait_ms, t.max_outstanding), (RTO_MIN_MS + 6, 1));
        assert_eq!(a.take_tcp_incidents(), TcpIncidents::default());
    }

    #[test]
    fn duplicate_ack_recovery_is_distinct_from_a_timeout() {
        let (a, client, b, _, mut wire) = connected();
        let data = vec![0; MSS * 4];
        assert_eq!(a.send(client, &data, None), data.len() as isize);
        let mut first = true;
        wire.round(&a, &b, &mut |_, frame| has_payload(frame) && std::mem::take(&mut first));
        let t = a.take_tcp_incidents();
        assert_eq!((t.fast_retransmits, t.timeouts, t.zero_windows), (1, 0, 0));
    }

    /// Frames cross in order, `delay` ns each way. `from_a` sees each frame `a` sends and
    /// keeps it (true) or loses it. A burst ends (the receiver's trailing ACK goes) when the next
    /// frame is two frame times away. Runs until `done` or the clock reaches `end`.
    fn delayed(a: &NetStack, b: &NetStack, delay: u64, end: u64, from_a: &mut dyn FnMut(&[u8]) -> bool, done: &mut dyn FnMut() -> bool) {
        let mut lines: [VecDeque<(u64, Vec<u8>)>; 2] = Default::default();
        let mut now = a.now().max(b.now());
        while now < end && !done() {
            let next = [a, b].map(|stack| now + stack.poll_timers_ns(now));
            let mut out = Vec::new();
            a.take_tx(&mut out);
            lines[0].extend(out.drain(..).filter(|f| from_a(f)).map(|f| (now + delay, f)));
            b.take_tx(&mut out);
            lines[1].extend(out.drain(..).map(|f| (now + delay, f)));
            let arrival = lines.iter().filter_map(|line| line.front().map(|f| f.0));
            now = arrival.chain(next).min().unwrap().min(end);
            for (line, to) in lines.iter_mut().zip([b, a]) {
                let burst = line.front().is_some_and(|f| f.0 <= now);
                while line.front().is_some_and(|f| f.0 <= now) {
                    to.receive_frame(&line.pop_front().unwrap().1, now);
                }
                if burst && line.front().is_none_or(|f| f.0 > now + 25_000) {
                    to.finish_rx_batch();
                }
            }
        }
    }

    #[test]
    fn one_loss_in_a_sack_flight_with_delayed_acks_is_repaired_once() {
        // 100 us each way; the receiver ACKs every second segment.
        let (a, b) = stacks();
        let listener = b.open(2, 1, 0) as u32;
        assert_eq!((b.bind(listener, 0, 7000), b.listen(listener, 1)), (0, 0));
        let client = a.open(2, 1, 0) as u32;
        assert_eq!(a.connect(client, addr(b.config().local_ip), 7000), -EINPROGRESS);
        let mut server = -EAGAIN;
        delayed(&a, &b, 100_000, 10 * MS, &mut |_| true, &mut || {
            server = b.accept(listener, &mut (0, 0));
            server >= 0
        });
        let bytes: Vec<u8> = (0..100 * MSS).map(|i| (i % 251) as u8).collect();
        assert_eq!(a.send(client, &bytes, None), bytes.len() as isize);
        let (mut segments, mut got, mut buf) = (0, Vec::new(), vec![0; bytes.len()]);
        delayed(&a, &b, 100_000, a.now() + 1000 * MS, &mut |f| {
            segments += usize::from(has_payload(f));
            !has_payload(f) || segments != 30
        }, &mut || {
            let n = b.recv(server as u32, &mut buf, 0, &mut (0, 0));
            got.extend_from_slice(&buf[..n.max(0) as usize]);
            got.len() == bytes.len()
        });
        assert!(got == bytes, "{} of {} bytes arrived", got.len(), bytes.len());
        let t = a.take_tcp_incidents();
        assert_eq!((t.fast_retransmits, t.timeouts, segments), (1, 0, 101));
        let entry = a.socket(client).unwrap();
        let sock = entry.data.lock().unwrap();
        let cc = &sock.tcp().unwrap().congestion;
        assert!(!cc.in_recovery() && cc.ssthresh >= 6 * MSS && cc.cwnd >= cc.ssthresh, "cwnd {} ssthresh {}", cc.cwnd, cc.ssthresh);
    }

    #[test]
    fn duplicate_reports_never_start_a_recovery() {
        let (a, client, b, server, _) = connected();
        let frames = paced_frames(&a, client, &[5; 10 * MSS]);
        let mut acks = Vec::new();
        for frame in &frames[..6] {
            b.receive_frame(frame, a.now());
        }
        b.finish_rx_batch();
        b.take_tx(&mut acks);
        for ack in acks.drain(..) {
            a.receive_frame(&ack, a.now());
        }
        let cwnd = |a: &NetStack| a.socket(client).unwrap().data.lock().unwrap().tcp().unwrap().congestion.cwnd;
        let before = cwnd(&a);
        // The fifth segment arrives again (a spurious retransmit), then the peer reports it
        // four times as a DSACK below its cumulative ACK while the rest is still in flight.
        b.receive_frame(&frames[4], a.now());
        b.take_tx(&mut acks);
        assert_eq!(acks.len(), 1);
        let entry = b.socket(server).unwrap();
        let mut sock = entry.data.lock().unwrap();
        let local = sock.local;
        let tcp = sock.tcp_mut().unwrap();
        let start = u32::from_be_bytes(frames[4][38..42].try_into().unwrap());
        let mut options = Options { count: 1, ..Options::default() };
        options.blocks[0] = Block { start, end: start.wrapping_add(MSS as u32) };
        assert!(seq_le(options.blocks[0].end, tcp.rcv_nxt));
        for _ in 0..4 {
            let blocks = options.blocks;
            b.segment(local, tcp.remote, Segment {
                seq: tcp.snd_nxt, ack: tcp.rcv_nxt, flags: TCP_ACK, window: tcp.advertise(),
                options: Options { blocks, ..options }, data: None,
            });
        }
        drop(sock);
        b.take_tx(&mut acks);
        assert_eq!(acks.len(), 5);
        let mut out = Vec::new();
        for ack in &acks {
            a.receive_frame(ack, a.now());
            a.take_tx(&mut out);
        }
        assert!(out.is_empty(), "{} frames went out for duplicate reports", out.len());
        assert_eq!(a.take_tcp_incidents().fast_retransmits, 0);
        let entry = a.socket(client).unwrap();
        let sock = entry.data.lock().unwrap();
        let tcp = sock.tcp().unwrap();
        assert_eq!((tcp.dup_acks, tcp.congestion.in_recovery()), (0, false));
        assert!(tcp.congestion.cwnd >= before && tcp.snd_nxt != tcp.snd_una);
    }

    #[test]
    fn a_late_original_after_a_retransmit_leaves_the_rest_of_the_flight_alone() {
        let mut cc = Congestion::new();
        cc.established(MSS, true, Some(200_000));
        let seg = |i: usize| (i * MSS) as u32;
        for i in 0..10 {
            cc.sent(seg(i), MSS, i as u64 * 10_000, None, 0);
        }
        // The second segment's SACK makes RACK repair the first; the rest stays in flight.
        let sack = Block { start: seg(1), end: seg(2) };
        assert!(!cc.ack(0, 0, seg(10), &[sack], 210_000).repair);
        let due = cc.rack_ns.unwrap();
        assert_eq!(cc.retransmit(due, seg(10), Loss::Rack), Some(Block { start: 0, end: seg(1) }));
        assert!(cc.in_recovery());
        // Its original was late, not lost: the cumulative ACK comes more than the minimum RTT
        // after the retransmit. It is a partial ACK, and nothing above it is lost.
        let late = due + 250_000;
        assert!(!cc.ack(0, seg(2), seg(10), &[], late).repair);
        assert_eq!(cc.rack_ns, None);
        assert_eq!(cc.retransmit(late, seg(10), Loss::Fast), None);
        assert_eq!(cc.retransmit(late + MS, seg(10), Loss::Rack), None);
        // After a timeout the same late ACK finds the whole flight lost.
        cc.timeout(late);
        assert_eq!(cc.retransmit(late, seg(10), Loss::Timeout), Some(Block { start: seg(2), end: seg(3) }));
        cc.ack(seg(2), seg(3), seg(10), &[], late + 250_000);
        assert!(cc.rack_ns.is_some_and(|due| due <= late + 250_000));
        assert_eq!(cc.retransmit(late + 250_000, seg(10), Loss::Rack), Some(Block { start: seg(3), end: seg(4) }));
    }

    #[test]
    fn send_buffer_option_caps_queued_bytes_without_losing_any() {
        let (a, client, b, server, mut wire) = connected();
        assert_eq!(a.set_opt(client, OPT_SNDBUF, -1), TX_CAP as i32);
        assert_eq!(a.set_opt(client, OPT_SNDBUF, 1), 0);
        assert_eq!(a.set_opt(client, OPT_SNDBUF, -1), TX_MIN as i32);
        let cap = 64 << 10;
        assert_eq!(a.set_opt(client, OPT_SNDBUF, cap as i64), 0);
        let data: Vec<u8> = (0..256 << 10).map(|i: usize| (i * 7 + i / 4093) as u8).collect();
        let mut sent = a.send(client, &data, None) as usize;
        assert_eq!(sent, cap);
        assert_eq!(a.send(client, &data[sent..], None), -EAGAIN as isize);
        assert_eq!(a.poll_events(client, POLLOUT), 0);
        let (mut got, mut buf) = (Vec::new(), vec![0; 8192]);
        while got.len() < data.len() {
            assert!(wire.now < 10_000, "the transfer stalled at {} bytes", got.len());
            if sent < data.len() {
                match a.send(client, &data[sent..], None) {
                    n if n > 0 => sent += n as usize,
                    n => assert_eq!(n, -EAGAIN as isize),
                }
            }
            assert!(a.socket(client).unwrap().data.lock().unwrap().tcp().unwrap().tx.len() <= cap);
            wire.round(&a, &b, &mut |_, _| false);
            loop {
                let n = b.recv(server, &mut buf, 0, &mut (0, 0));
                if n <= 0 { break; }
                got.extend_from_slice(&buf[..n as usize]);
            }
        }
        assert!(got == data, "the stream arrived in order and intact");
        // A listener's connections start with its send buffer.
        let listener = b.open(2, 1, 0) as u32;
        assert_eq!((b.bind(listener, 0, 7001), b.listen(listener, 1)), (0, 0));
        assert_eq!(b.set_opt(listener, OPT_SNDBUF, 32 << 10), 0);
        let second = a.open(2, 1, 0) as u32;
        assert_eq!(a.connect(second, addr(b.config().local_ip), 7001), -EINPROGRESS);
        wire.round(&a, &b, &mut |_, _| false);
        let accepted = b.accept(listener, &mut (0, 0));
        assert!(accepted >= 0);
        assert_eq!(b.set_opt(accepted as u32, OPT_SNDBUF, -1), 32 << 10);
    }

    /// A 150 ms round trip, longer than the least RTO: nothing is lost, so nothing goes twice.
    #[test]
    fn a_path_slower_than_the_least_timeout_sends_each_segment_once() {
        let (a, b) = stacks();
        let listener = b.open(2, 1, 0) as u32;
        assert_eq!((b.bind(listener, 0, 7000), b.listen(listener, 1)), (0, 0));
        let client = a.open(2, 1, 0) as u32;
        assert_eq!(a.connect(client, addr(b.config().local_ip), 7000), -EINPROGRESS);
        let (mut air, mut syns, mut requests, mut asked) = (VecDeque::new(), 0, 0, false);
        for now in (0..1000).step_by(5) {
            let mut out = Vec::new();
            a.poll_timers(now, &mut out);
            for frame in out.drain(..) {
                syns += usize::from(is_syn(&frame));
                requests += usize::from(has_payload(&frame));
                air.push_back((now + 75, true, frame));
            }
            b.poll_timers(now, &mut out);
            air.extend(out.drain(..).map(|frame| (now + 75, false, frame)));
            while air.front().is_some_and(|(at, ..)| *at <= now) {
                let (_, to_b, frame) = air.pop_front().unwrap();
                let stack = if to_b { &b } else { &a };
                stack.receive_frame(&frame, now * MS);
                stack.finish_rx_batch();
            }
            if !asked && a.poll_events(client, POLLOUT) == POLLOUT {
                assert_eq!(a.send(client, b"request", None), 7);
                asked = true;
            }
        }
        assert!(asked, "the connection was made");
        // The tail loss probe waits two round trips, longer than an answer takes.
        assert_eq!((syns, requests), (1, 1));
        assert_eq!(a.take_tcp_incidents(), TcpIncidents::default());
        let sock = a.socket(client).unwrap();
        let sock = sock.data.lock().unwrap();
        assert!(sock.tcp().unwrap().congestion.srtt_us >= 150_000, "the handshake measured the path");
    }

    #[test]
    fn a_larger_receive_buffer_holds_a_burst_of_datagrams() {
        let (a, b) = stacks();
        let (sender, receiver) = (a.open(2, 2, 0) as u32, b.open(2, 2, 0) as u32);
        assert_eq!(b.bind(receiver, 0, 443), 0);
        let burst = || {
            let (mut frames, mut held, mut buf) = (Vec::new(), 0, [0; 1500]);
            for _ in 0..1000 {
                assert_eq!(a.send(sender, &[7; 1200], Some((addr([10, 0, 2, 2]), 443))), 1200);
            }
            a.take_tx(&mut frames);
            for frame in &frames { b.receive_frame(frame, MS); }
            while b.recv(receiver, &mut buf, 0, &mut (0, 0)) > 0 { held += 1; }
            held
        };
        assert_eq!(b.set_opt(receiver, OPT_RCVBUF, -1), UDP_QUEUE_BYTES as i32);
        assert_eq!(burst(), UDP_QUEUE_BYTES / 1200);
        assert_eq!(b.set_opt(receiver, OPT_RCVBUF, i64::from(i32::MAX)), 0);
        assert_eq!(b.set_opt(receiver, OPT_RCVBUF, -1), UDP_QUEUE_MAX as i32);
        assert_eq!(burst(), 1000);
    }

    #[test]
    fn raw_refusal_yields_and_preserves_order_across_service_passes() {
        let mut tx = RawTx::default();
        tx.frames = vec![vec![1], vec![2], vec![3]];
        let mut attempts = Vec::new();
        assert!(!tx.flush(3, || 100, |f| {
            attempts.push(f[0]);
            if f[0] == 1 { 0 } else { -EAGAIN }
        }));
        assert_eq!(attempts, [1, 2]);
        tx.frames.extend([vec![4], vec![5]]);
        assert!(!tx.flush(3, || 103, |f| { attempts.push(f[0]); -EAGAIN }));
        assert_eq!(attempts, [1, 2, 2]);
        assert_eq!(tx.take_incidents(), RawIncidents { refused: 2, max_wait_ms: 3, errors: 0, overflow: 1 });
        tx.frames.push(vec![6]);
        assert!(tx.flush(3, || 107, |f| {
            attempts.push(f[0]);
            if f[0] == 3 { -EINVAL } else { 0 }
        }));
        assert_eq!(attempts, [1, 2, 2, 2, 3, 4, 6]);
        assert_eq!(tx.take_incidents(), RawIncidents { refused: 0, max_wait_ms: 7, errors: 1, overflow: 0 });
        assert_eq!(tx.take_incidents(), RawIncidents::default());
    }

    #[test]
    fn connected_udp_reports_the_source_for_directed_broadcast_discovery() {
        let ip = [192, 0, 2, 10];
        let net = NetStack::new(NetConfig::static_ipv4(A_MAC, ip, B_MAC, [192, 0, 2, 1]), [1; 32]);
        let probe = net.open(2, SOCK_DGRAM, 0) as u32;
        assert_eq!(net.bind(probe, 0, 0), 0);
        let mut local = (0, 0);
        assert_eq!(net.get_addr(probe, 0, &mut local), 0);
        assert_eq!(local.0, 0);
        let port = local.1;
        assert_ne!(port, 0);
        let remote = addr([198, 51, 100, 1]);
        assert_eq!(net.connect(probe, remote, 9), 0);
        assert_eq!(net.get_addr(probe, 0, &mut local), 0);
        assert_eq!(local, (addr(ip), port));
        let mut peer = (0, 0);
        assert_eq!(net.get_addr(probe, 1, &mut peer), 0);
        assert_eq!(peer, (remote, 9));
        let mut frames = Vec::new();
        net.take_tx(&mut frames);
        assert!(frames.is_empty(), "a UDP route lookup sent traffic");

        let mut broadcast = ip_of(local.0);
        broadcast[3] = 255;
        let discovery = net.open(2, SOCK_DGRAM, 0) as u32;
        assert_eq!(net.set_opt(discovery, OPT_BROADCAST, 1), 0);
        assert_eq!(net.send(discovery, b"query", Some((addr(broadcast), 10024))), 5);
        net.take_tx(&mut frames);
        assert_eq!(frames.len(), 1);
        assert_eq!(&frames[0][..6], &[0xff; 6]);
        assert_eq!(&frames[0][26..30], &ip);
        assert_eq!(&frames[0][30..34], &broadcast);
        assert_eq!(net.connect(probe, addr([127, 0, 0, 1]), 9), 0);
        assert_eq!(net.get_addr(probe, 0, &mut local), 0);
        assert_eq!(local, (addr([127, 0, 0, 1]), port));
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

        // The handshake, its first SYN lost: the SYN goes again after the initial RTO.
        let client = a.open(2, 1, 0) as u32;
        assert_eq!(a.connect(client, addr([10, 0, 2, 2]), 7000), -EINPROGRESS);
        let mut first_syn = true;
        for _ in 0..RTO_INITIAL_NS / MS / 10 + 5 {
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
        a.reset(&mut a.socket(early).unwrap().data.lock().unwrap(), 0);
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

        // The host's responder and an app's share the mDNS port: both hear the group, and the
        // first bound gets the unicast datagrams until it closes.
        let second = b.open(2, 2, 0) as u32;
        assert_eq!(b.bind(second, 0, 5353), 0);
        assert_eq!(b.set_opt(second, OPT_ADD_MEMBERSHIP, i64::from(addr([224, 0, 0, 251]))), 0);
        b.on_rx_frame(&frames[0], wire.now, &mut reply_tx);
        for id in [mb, second] {
            let n = b.recv(id, &mut buf, 0, &mut from);
            assert_eq!(&buf[..n as usize], b"mdns-ping");
            assert!(b.recv(id, &mut buf, 0, &mut from) < 0, "one copy each");
        }
        for owner in [mb, second] {
            assert_eq!(a.send(ua, b"unicast", Some((addr([192, 0, 2, 20]), 5353))), 7);
            wire.round(&a, &b, &mut |_, _| false);
            let n = b.recv(owner, &mut buf, 0, &mut from);
            assert_eq!(&buf[..n as usize], b"unicast");
            if owner == mb {
                assert!(b.recv(second, &mut buf, 0, &mut from) < 0, "a unicast datagram has one receiver");
                b.close(mb);
            }
        }
        b.on_rx_frame(&frames[0], wire.now, &mut reply_tx);
        let n = b.recv(second, &mut buf, 0, &mut from);
        assert_eq!(&buf[..n as usize], b"mdns-ping");
        let other = b.open(2, 2, 0) as u32;
        assert_eq!(b.bind(other, 0, 5000), -EADDRINUSE, "no other UDP port is shared");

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
