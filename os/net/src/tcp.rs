//! TCP and UDP over IPv4 on the machine's links, without I/O of its own.
//!
//! Frames come in through `on_rx_frame`; what the stack sends piles up for `take_tx` (and is
//! handed out by `on_rx_frame` and `poll_timers` too). Timers run on the time those two are
//! given. The socket methods mirror the C library's socket calls one to one and never block:
//! they answer `-EAGAIN` or `-EINPROGRESS`, and `wait` sleeps until a socket is ready.
//!
//! - Interfaces (`IfId`): each has its own address, neighbours, gateway and queue of outgoing
//!   frames, and takes in only what is sent to its own address. The functions without an interface
//!   are the first one's. A connection stays on the interface it was made on. A packet of an
//!   unbound socket goes to the only link its destination is on, else by the first interface that
//!   is up and has an address (`Link::egress`).
//! - `127.0.0.0/8` and the machine's own addresses are delivered inside the stack, never on the
//!   wire.
//! - TCP negotiates window scaling and selective acknowledgements. Each
//!   connection has its own NewReno send clock, loss timers and reassembly.
//! - A read-locked index maps endpoints to socket handles. A socket lock
//!   protects just that connection, including readiness and timer changes.
//!   The table precedes socket locks, which precede link and timer locks.
//!   Loopback and tunnel input always run after unlocking the sender.
//! - Trust follows where a frame came from (`FrameOrigin`), never the addresses it claims.

#[path = "congestion.rs"]
mod congestion;
#[path = "packet_pool.rs"]
mod packet_pool;

use congestion::{Block, Congestion, Loss, RTO_INITIAL_NS, RTO_MAX_NS};
use packet_pool::{checksum, ring_slices, FrameBuf, PacketPool};
use crate::wireguard::{WgAction, WgConfig, WgOutput, WireGuardDevice, WG_MTU};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The text a connection to the banner port gets: what a live patch of this file changes.
#[inline(never)]
pub fn banner() -> &'static str {
    "makepad-net v1"
}

/// A network interface. The first one that is up carries what no rule sends elsewhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum IfId {
    Ethernet = 0,
    Wifi = 1,
}

impl IfId {
    pub const ALL: [Self; 2] = [Self::Ethernet, Self::Wifi];
}

/// The machine's place on one link.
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
pub const ECONNABORTED: i32 = 103;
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
pub const POLLRDHUP: i16 = 0x2000;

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
/// `set_opt`: keeps a socket that has no address yet to one interface (`val`: its `IfId`), both
/// ways and past any tunnel. UDP sockets on different interfaces may share a port.
pub const OPT_BIND_IFACE: u32 = 0x10B;
/// In a socket id: a wait for any change since the generation in the other bits.
pub const POLL_SET: u32 = 1 << 31;
pub const MSG_PEEK: i32 = 2;

const AF_INET: i32 = 2;
const SOCK_STREAM: i32 = 1;
const SOCK_DGRAM: i32 = 2;
const IP_PROTO_ICMP: u8 = 1;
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
/// How often a SYN|ACK goes again: most that nobody answers went to an invented address.
const SYN_ACK_RETRIES: u32 = 3;
/// Handshakes a listener has under way at once. One more ends the oldest.
const HALF_OPEN_MAX: usize = 256;
/// An idle connection asks its peer for a sign of life after this time, then this often, and
/// ends after so many questions without an answer.
const KEEP_IDLE_NS: u64 = 120_000 * MS;
const KEEP_INTERVAL_NS: u64 = 15_000 * MS;
const KEEP_PROBES: u32 = 5;
/// How long a connection its application closed waits for a peer that keeps its window shut.
const ORPHAN_ZERO_NS: u64 = 60_000 * MS;
/// Ranges received ahead of a hole. A segment that would make one more waits for its repeat.
const MAX_RANGES: usize = 256;
/// How far ahead of a hole data is kept before the peer has delivered any: beyond what a
/// sender's slow start has in flight.
const RX_AHEAD: usize = 64 << 10;
/// The unread TCP bytes of all sockets above which each socket's window shrinks to `RX_FLOOR`.
const RX_BUDGET: usize = 64 << 20;
const RX_FLOOR: usize = 64 << 10;
/// Frames one call takes off the loopback queue: several full windows. The rest wait for the
/// next service pass.
const LOOPBACK_BUDGET: usize = 4 * TX_CAP / MSS;
/// Segment sizes to try when full ones keep getting lost, and the least a path may ask for.
const TUNNELED_MSS: usize = 1200;
const LEAST_MSS: usize = 536;
const TIME_WAIT_MS: u64 = 2000;
/// How long an orphaned connection waits in FIN_WAIT_2 for the peer's FIN.
const FIN_WAIT2_MS: u64 = 30_000;
const UDP_MAX_PAYLOAD: usize = 1472;
const UDP_QUEUE_BYTES: usize = 256 << 10;
const UDP_QUEUE_MIN: usize = 4 << 10;
const UDP_QUEUE_MAX: usize = 4 << 20;
const EPHEMERAL_FIRST: u16 = 49152;

type Addr = ([u8; 4], u16);

/// Where a packet came from, which its addresses cannot prove.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameOrigin {
    Wire(IfId),
    Loopback,
    Tunnel,
}

impl FrameOrigin {
    fn iface(self) -> Option<IfId> {
        match self {
            Self::Wire(iface) => Some(iface),
            Self::Loopback | Self::Tunnel => None,
        }
    }
}

/// The unread bytes a socket adds to those of the whole stack.
#[derive(Default)]
struct RxCharge {
    total: Arc<AtomicUsize>,
    held: usize,
}

impl RxCharge {
    fn set(&mut self, bytes: usize) {
        if bytes >= self.held {
            self.total.fetch_add(bytes - self.held, Ordering::Relaxed);
        } else {
            self.total.fetch_sub(self.held - bytes, Ordering::Relaxed);
        }
        self.held = bytes;
    }

    fn crowded(&self) -> bool {
        self.total.load(Ordering::Relaxed) >= RX_BUDGET
    }
}

impl Drop for RxCharge {
    fn drop(&mut self) {
        self.set(0);
    }
}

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
    /// The interface of the connection, `None` for one inside this machine or through the tunnel.
    via: Option<IfId>,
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
    /// Bytes the peer delivered in order, which bounds what is kept ahead of a hole.
    delivered: usize,
    charge: RxCharge,
    recent: u32,
    pending_fin: Option<u32>,
    /// Listening: the handshakes under way, oldest first.
    half_open: VecDeque<u32>,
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
    /// When the peer last sent something valid, and the probes (of a shut window or an idle
    /// connection) it left unanswered since.
    heard_ns: u64,
    unanswered: u32,
    /// When the application closed the socket.
    orphaned_ns: Option<u64>,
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
    fn new(rx_total: &Arc<AtomicUsize>) -> Tcp {
        Tcp {
            state: TcpState::Closed,
            remote: ([0; 4], 0),
            via: None,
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
            delivered: 0,
            charge: RxCharge { total: rx_total.clone(), held: 0 },
            recent: 0,
            pending_fin: None,
            half_open: VecDeque::new(),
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
            heard_ns: 0,
            unanswered: 0,
            orphaned_ns: None,
            dup_acks: 0,
            dead: false,
            backlog: 0,
            accept_q: VecDeque::new(),
            parent: None,
        }
    }

    fn window(&self) -> usize {
        let cap = if self.charge.crowded() { RX_FLOOR } else { RX_CAP };
        let room = cap.saturating_sub(self.ready);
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
        let mut next = self.deadline.or(self.keep_alive_at());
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

    /// When an idle connection next asks whether its peer is still there. With something in
    /// flight, its own timer finds that out.
    fn keep_alive_at(&self) -> Option<u64> {
        let idle = self.deadline.is_none() && self.remote.0[0] != 127
            && matches!(self.state, TcpState::Established | TcpState::CloseWait | TcpState::FinWait2);
        idle.then(|| self.heard_ns + KEEP_IDLE_NS + u64::from(self.unanswered) * KEEP_INTERVAL_NS)
    }

    fn established(&mut self, now: u64, ack: u32, window: u32) {
        self.state = TcpState::Established;
        self.heard_ns = now;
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
        let window = self.window();
        if offset >= window {
            return;
        }
        let mut n = (data.len() - skip).min(window - offset);
        if let Some(end) = self.pending_fin {
            n = n.min((end.wrapping_sub(self.rcv_nxt) as usize).saturating_sub(offset));
        }
        let end = start.wrapping_add(n as u32);
        if offset != 0 {
            // Refused data comes again, once the hole before it is filled.
            let ahead = RX_AHEAD.saturating_add(self.delivered.saturating_mul(2));
            let i = self.ranges.partition_point(|r| seq_lt(r.end, start));
            let joins = self.ranges.get(i).is_some_and(|r| seq_le(r.start, end));
            if offset + n > ahead || (self.ranges.len() >= MAX_RANGES && !joins) {
                return;
            }
        }
        if fin && skip + n == data.len() && offset + n < window {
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
                let taken = through.wrapping_sub(self.rcv_nxt) as usize;
                self.ready += taken;
                self.delivered = self.delivered.saturating_add(taken);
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
        self.charge.set(self.rx.len());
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
    queue: VecDeque<(Addr, u16)>,
    /// Each empty datagram occupies one byte so rx.len() is the SO_RCVBUF charge.
    rx: VecDeque<u8>,
    queue_cap: usize,
    broadcast: bool,
    multicast_groups: Vec<[u8; 4]>,
}

fn copy_ring_prefix(ring: &VecDeque<u8>, available: usize, out: &mut [u8]) -> usize {
    let n = out.len().min(available);
    assert!(n <= ring.len());
    let (first, second) = ring_slices(ring, 0, n);
    out[..first.len()].copy_from_slice(first);
    if !second.is_empty() {
        out[first.len()..n].copy_from_slice(second);
    }
    n
}

enum Kind {
    Tcp(Box<Tcp>),
    Udp(Udp),
}

struct Sock {
    kind: Kind,
    local: Addr,
    /// The one interface it uses (`OPT_BIND_IFACE`).
    iface: Option<IfId>,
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
        tcp.tx = VecDeque::new();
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
                        let read_shut = t.rx_closed || t.read_shutdown || t.dead;
                        if t.ready != 0 || read_shut {
                            ev |= POLLIN;
                        }
                        if read_shut {
                            ev |= POLLRDHUP;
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
// always listener first, in any order with its write lock. A thread that panicked with a lock
// poisons nothing for the others: `NetStack::recover` puts the state in order again.
impl Socket {
    #[cfg_attr(relax, relax::lock_rank(20))]
    fn lock(&self) -> MutexGuard<'_, Sock> {
        self.data.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A second socket, while the caller holds one and the table.
    #[cfg_attr(relax, relax::lock_rank(21))]
    fn lock_nested(&self, _table: &Table) -> MutexGuard<'_, Sock> {
        self.data.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The listener of a connection the caller unlinks from the table.
    #[cfg_attr(relax, relax::lock_rank(22))]
    fn lock_parent(&self, _table: &Table) -> MutexGuard<'_, Sock> {
        self.data.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Default)]
struct Table {
    slots: Vec<Option<Arc<Socket>>>,
    free: Vec<u32>,
    connections: HashMap<(Addr, Addr), u32>,
    listeners: HashMap<Addr, u32>,
    /// The UDP sockets bound to an address. Except on the mDNS port, an interface has one.
    udp: HashMap<Addr, Vec<u32>>,
    ports: HashMap<(bool, u16), Vec<u32>>,
    /// Where the search for a free port starts, unknown to those who would forge an answer.
    port_seed: [u8; 32],
    port_counter: u64,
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
            self.port_counter += 1;
            let digest = crate::crypto::sha256(&[&self.port_seed[..], &self.port_counter.to_le_bytes(), b"port"].concat());
            let start = u16::from_le_bytes([digest[0], digest[1]]);
            for i in 0..=u16::MAX - EPHEMERAL_FIRST {
                let candidate = start.wrapping_add(i) | EPHEMERAL_FIRST;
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
                let apart = !tcp && sock.iface.is_some() && other.iface.is_some() && sock.iface != other.iface;
                let overlaps = !apart && (other.local.0 == ip || other.local.0 == [0; 4] || ip == [0; 4]);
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
                    listener.half_open.retain(|&child| child != id);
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

    /// Finds the sockets by address again, all but the connections.
    fn index(&mut self, id: u32, sock: &Sock) {
        let tcp = sock.is_tcp();
        if sock.local.1 != 0 {
            self.ports.entry((tcp, sock.local.1)).or_default().push(id);
        }
        if sock.tcp().is_some_and(|t| t.state == TcpState::Listen) {
            self.listeners.insert(sock.local, id);
        }
        if !tcp && sock.bound {
            self.udp.entry(sock.local).or_default().push(id);
        }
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
        self.gate.lock().unwrap_or_else(PoisonError::into_inner)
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
                guard = self.changed.wait_timeout(guard, left).unwrap_or_else(PoisonError::into_inner).0;
            } else {
                guard = self.changed.wait(guard).unwrap_or_else(PoisonError::into_inner);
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

struct Iface {
    cfg: NetConfig,
    /// Whether its link carries frames.
    up: bool,
    arp: ArpTable,
    tx: Vec<Vec<u8>>,
}

struct Link {
    ifaces: [Iface; IfId::ALL.len()],
    wg: Option<WireGuardDevice>,
    wg_rand_counter: u64,
    /// Emptied, for the next call on `wg`.
    wg_actions: Vec<WgAction>,
    seed: [u8; 32],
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
    ready_hook: OnceLock<fn(u32, i16)>,
    now_ns: AtomicU64,
    isn_counter: AtomicU64,
    ident: AtomicU32,
    incidents: Mutex<TcpIncidents>,
    /// The unread bytes of every TCP socket.
    rx_total: Arc<AtomicUsize>,
}

impl NetStack {
    /// The first interface starts up with `cfg`, the others down and without an address.
    pub fn new(cfg: NetConfig, seed: [u8; 32]) -> Self {
        let iface = |id| {
            let first = id == IfId::Ethernet;
            let cfg = if first { cfg } else { NetConfig::static_ipv4([0; 6], [0; 4], [0; 6], [0; 4]) };
            Iface { cfg, up: first, arp: ArpTable::new(&cfg), tx: Vec::new() }
        };
        Self {
            table: RwLock::new(Table { port_seed: seed, ..Table::default() }),
            link: Mutex::new(Link {
                ifaces: IfId::ALL.map(iface), seed, wg: None, wg_rand_counter: 0, wg_actions: Vec::new(),
                loopback: VecDeque::new(), tunnel_rx: VecDeque::new(), now: 0,
            }),
            pool: PacketPool::default(),
            timers: Mutex::new(Timers::default()),
            poll: PollSet::default(),
            ready_hook: OnceLock::new(),
            now_ns: AtomicU64::new(0),
            isn_counter: AtomicU64::new(0),
            ident: AtomicU32::new(1),
            incidents: Mutex::new(TcpIncidents::default()),
            rx_total: Arc::default(),
        }
    }

    /// `hook(id, events)` is told of every socket that becomes ready for something it was not
    /// ready for, and of each arrival (a datagram, bytes, a connection) and each ACK that frees
    /// room, also on top of what is there: an edge-triggered watcher counts those. It runs under
    /// the socket's lock, maybe the table's too, and must not call the stack. False when there is
    /// one already.
    pub fn set_ready_hook(&self, hook: fn(u32, i16)) -> bool {
        self.ready_hook.set(hook).is_ok()
    }

    /// Wakes whoever waits for socket `id` when it is ready for something it was not in `old`, and
    /// tells the hook that and what of `edges` it is ready for. The poll sets hear all the hook
    /// does, after it: a sleeper there may look at what it changed (an epoll beside a socket).
    fn wake_ready(&self, id: u32, entry: &Socket, sock: &Sock, old: i16, edges: i16) {
        let events = sock.events();
        let news = events & (!old | edges);
        if news != 0 {
            if let Some(hook) = self.ready_hook.get() { hook(id, news); }
            if events & !old != 0 { entry.changed.notify_all(); }
            self.poll.signal();
        }
    }

    /// Puts the stack in order after a panic in the middle of its work. Listeners and datagram
    /// sockets stay, connections end with an error, and what was on its way is dropped.
    pub fn recover(&self) {
        {
            let mut link = self.link();
            for iface in &mut link.ifaces {
                iface.arp = ArpTable::new(&iface.cfg);
                iface.tx.clear();
            }
            link.loopback.clear();
            link.tunnel_rx.clear();
        }
        let mut table = self.write_table();
        *self.timers() = Timers::default();
        let old = std::mem::take(&mut *table);
        table.port_seed = old.port_seed;
        table.port_counter = old.port_counter;
        for (id, slot) in old.slots.into_iter().enumerate() {
            let id = id as u32;
            table.slots.push(None);
            let Some(entry) = slot else {
                table.free.push(id);
                continue;
            };
            let mut sock = entry.lock();
            let before = sock.events();
            match &mut sock.kind {
                Kind::Udp(udp) => {
                    udp.queue.clear();
                    udp.rx.clear();
                }
                Kind::Tcp(tcp) => {
                    tcp.half_open.clear();
                    tcp.accept_q.clear();
                    if !matches!(tcp.state, TcpState::Listen | TcpState::Closed) {
                        tcp.rx = VecDeque::new();
                        tcp.ready = 0;
                        tcp.charge.set(0);
                        sock.abort(ECONNABORTED);
                    }
                }
            }
            if sock.user_open {
                table.index(id, &sock);
                table.slots[id as usize] = Some(entry.clone());
            } else {
                sock.retired = true;
                table.free.push(id);
            }
            self.wake_ready(id, &entry, &sock, before, 0);
            entry.changed.notify_all();
        }
        drop(table);
        self.poll.signal();
    }

    #[cfg_attr(relax, relax::lock_rank(10))]
    fn read_table(&self) -> RwLockReadGuard<'_, Table> {
        self.table.read().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg_attr(relax, relax::lock_rank(10))]
    fn write_table(&self) -> RwLockWriteGuard<'_, Table> {
        self.table.write().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg_attr(relax, relax::lock_rank(30))]
    fn link(&self) -> MutexGuard<'_, Link> {
        self.link.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg_attr(relax, relax::lock_rank(40))]
    fn timers(&self) -> MutexGuard<'_, Timers> {
        self.timers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg_attr(relax, relax::lock_rank(50))]
    fn incidents(&self) -> MutexGuard<'_, TcpIncidents> {
        self.incidents.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn config(&self) -> NetConfig {
        self.config_on(IfId::Ethernet)
    }
    pub fn reconfigure(&self, cfg: NetConfig) {
        self.reconfigure_on(IfId::Ethernet, cfg);
    }
    pub fn change_link(&self, cfg: NetConfig) {
        self.change_link_on(IfId::Ethernet, cfg);
    }
    pub fn forget_neighbours(&self) {
        self.forget_neighbours_on(IfId::Ethernet);
    }
    pub fn set_link_speed(&self, mbps: u32) {
        self.set_link_speed_on(IfId::Ethernet, mbps);
    }

    pub fn config_on(&self, iface: IfId) -> NetConfig {
        self.link().on(iface).cfg
    }

    /// Connections from an address this replaces end with an error.
    pub fn reconfigure_on(&self, iface: IfId, cfg: NetConfig) {
        let old = {
            let mut link = self.link();
            let own = link.on_mut(iface);
            if cfg.gateway_ip != [0; 4] && cfg.gateway_mac != [0; 6] {
                own.arp.learn(cfg.gateway_ip, cfg.gateway_mac, self.now() / MS);
            }
            std::mem::replace(&mut own.cfg, cfg)
        };
        self.drop_address(iface, old.local_ip, cfg.local_ip);
    }

    /// Moves the interface to another link. Addresses learned on the old one say nothing about it,
    /// frames that still wait were for it, and connections from its address end with an error. The
    /// other interfaces notice nothing.
    pub fn change_link_on(&self, iface: IfId, cfg: NetConfig) {
        let old = {
            let mut link = self.link();
            let own = link.on_mut(iface);
            own.arp = ArpTable::new(&cfg);
            for frame in own.tx.drain(..) { self.pool.recycle(frame); }
            std::mem::replace(&mut own.cfg, cfg)
        };
        self.drop_address(iface, old.local_ip, cfg.local_ip);
    }

    /// The same card has a link again, perhaps to other neighbours.
    pub fn forget_neighbours_on(&self, iface: IfId) {
        let mut link = self.link();
        let own = link.on_mut(iface);
        own.arp = ArpTable::new(&own.cfg);
    }

    /// Whether the interface's link carries frames: unbound sockets leave one that does not. Its
    /// address and connections stay, for a link that comes back.
    pub fn set_link_up(&self, iface: IfId, up: bool) {
        self.link().on_mut(iface).up = up;
    }

    /// Whether the interface has a link and an address.
    pub fn is_configured(&self, iface: IfId) -> bool {
        let link = self.link();
        link.on(iface).up && link.on(iface).has_address()
    }

    /// The interface of a packet no rule sends elsewhere.
    pub fn default_iface(&self) -> IfId {
        self.link().default_iface()
    }

    /// Ends the interface's connections from the address `old` when `new` took its place. Their
    /// peers cannot reach them, nor be told.
    fn drop_address(&self, iface: IfId, old: [u8; 4], new: [u8; 4]) {
        if old == [0; 4] || old == new { return; }
        let ids: Vec<u32> = self.read_table().connections.iter().filter(|((local, _), _)| local.0 == old).map(|(_, &id)| id).collect();
        for id in ids {
            let Some(entry) = self.socket(id) else { continue };
            let mut sock = entry.lock();
            // Between the two locks the number may have gone to another socket.
            if sock.retired || sock.local.0 != old
                || sock.tcp().is_none_or(|t| t.state == TcpState::Listen || t.via.is_some_and(|via| via != iface)) { continue; }
            let before = sock.events();
            sock.abort(ECONNABORTED);
            self.publish(id, &entry, &sock, before, 0);
            drop(sock);
            self.reap(id, &entry);
        }
    }

    /// The link changed speed (0: not known): live connections send at the new pace.
    pub fn set_link_speed_on(&self, iface: IfId, mbps: u32) {
        self.link().on_mut(iface).cfg.link_speed_mbps = mbps;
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

    fn publish(&self, id: u32, entry: &Socket, sock: &Sock, old: i16, edges: i16) {
        if let Some(tcp) = sock.tcp() {
            self.timers().set(id, Some(tcp));
        }
        self.wake_ready(id, entry, sock, old, edges);
    }

    pub fn on_rx_frame(&self, frame: &[u8], now_ms: u64, tx_out: &mut Vec<Vec<u8>>) {
        self.receive_frame(frame, now_ms.saturating_mul(MS));
        self.finish_rx_batch();
        self.take_tx(tx_out);
    }

    /// The resident driver uses a nanosecond clock and drains TX once per burst.
    pub fn receive_frame(&self, frame: &[u8], now_ns: u64) {
        self.receive_frame_on(IfId::Ethernet, frame, now_ns);
    }

    pub fn receive_frame_on(&self, iface: IfId, frame: &[u8], now_ns: u64) {
        self.advance_clock(now_ns);
        self.input(frame, FrameOrigin::Wire(iface));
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
        self.take_tx_on(IfId::Ethernet, out);
    }

    pub fn take_tx_on(&self, iface: IfId, out: &mut Vec<Vec<u8>>) {
        out.append(&mut self.link().on_mut(iface).tx);
    }

    /// Preserve wire order through device backpressure and recycle completed frames.
    pub fn flush_tx(&self, tx: &mut RawTx, retry_bytes: usize, send: impl FnMut(&[u8]) -> i32) -> bool {
        self.flush_tx_on(IfId::Ethernet, tx, retry_bytes, send)
    }

    pub fn flush_tx_on(&self, iface: IfId, tx: &mut RawTx, retry_bytes: usize, send: impl FnMut(&[u8]) -> i32) -> bool {
        self.take_tx_on(iface, &mut tx.frames);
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
            (SOCK_STREAM, 0 | 6) => Kind::Tcp(Box::new(Tcp::new(&self.rx_total))),
            (SOCK_DGRAM, 0 | 17) => Kind::Udp(Udp {
                remote: None, queue: VecDeque::new(), rx: VecDeque::new(), queue_cap: UDP_QUEUE_BYTES,
                broadcast: false, multicast_groups: Vec::new(),
            }),
            (SOCK_STREAM | SOCK_DGRAM, _) => return -EPROTONOSUPPORT,
            _ => return -EINVAL,
        };
        self.write_table().insert(Sock {
            kind, local: ([0; 4], 0), iface: None, bound: false, reuse: false,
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
        let (via, source) = self.link().path(sock.iface, sock.local.0, remote.0);
        let local = (source, sock.local.1);
        if table.connections.contains_key(&(local, remote)) { return -EADDRINUSE; }
        table.connections.insert((local, remote), id);
        sock.local = local;
        let tcp = sock.tcp_mut().unwrap();
        tcp.state = TcpState::SynSent;
        tcp.remote = remote;
        tcp.via = via;
        tcp.iss = self.isn();
        tcp.snd_una = tcp.iss;
        tcp.snd_nxt = tcp.iss.wrapping_add(1);
        tcp.syn_ns = self.now();
        tcp.deadline = Some(tcp.syn_ns + tcp.rto);
        self.syn(local, tcp);
        self.publish(id, &entry, &sock, 0, 0);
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
            let (via, src) = self.link().path(sock.iface, local.0, remote.0);
            let frame = self.pool.frame(42).udp((src, local.1), remote, data);
            self.route(frame, via, src, remote.0, IP_PROTO_UDP);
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
        self.publish(id, &entry, &sock, old, 0);
        drop(sock);
        self.run_loopback();
        n as isize
    }

    /// Copy the readable prefix or one datagram. An empty live socket returns -EAGAIN.
    pub fn recv(&self, id: u32, out: &mut [u8], flags: i32, from: &mut (u32, u16)) -> isize {
        self.recv_with_window_update(id, out, flags, from, || {})
    }

    /// Like `recv`, calling `on_update` after releasing the socket only
    /// when a TCP window update needs output service.
    pub fn recv_with_window_update(&self, id: u32, out: &mut [u8], flags: i32, from: &mut (u32, u16),
        on_update: impl FnOnce()) -> isize {
        let Some(entry) = self.socket(id) else { return -EBADF as isize };
        let mut sock = entry.lock();
        if !sock.user_open { return -EBADF as isize; }
        let local = sock.local;
        if let Kind::Udp(udp) = &mut sock.kind {
            let Some(&(addr, len)) = udp.queue.front() else { return -EAGAIN as isize };
            let len = usize::from(len);
            let n = copy_ring_prefix(&udp.rx, len, out);
            *from = (ip_be(addr.0), addr.1);
            if flags & MSG_PEEK == 0 {
                udp.queue.pop_front();
                udp.rx.drain(..len.max(1));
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
        let n = copy_ring_prefix(&tcp.rx, tcp.ready, out);
        if flags & MSG_PEEK == 0 {
            tcp.rx.drain(..n);
            tcp.ready -= n;
            tcp.charge.set(tcp.rx.len());
            let window = tcp.window();
            if tcp.synchronized() && (window >= tcp.adv_wnd + WINDOW_UPDATE || (tcp.adv_wnd < MSS && window >= MSS)) {
                self.ack(local, tcp);
                self.timers().set(id, Some(tcp));
                drop(sock);
                self.run_loopback();
                on_update();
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
        self.publish(id, &entry, &sock, old, 0);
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
        let old = sock.events();
        sock.user_open = false;
        let local = sock.local;
        if let Some(tcp) = sock.tcp_mut() {
            tcp.orphaned_ns = Some(self.now());
            match tcp.state {
                TcpState::Listen => {
                    for child in tcp.half_open.drain(..).chain(tcp.accept_q.drain(..)) {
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
            self.wake_ready(id, &entry, &sock, old, 0);
        } else {
            self.publish(id, &entry, &sock, 0, 0);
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
                sock = entry.changed.wait_timeout(sock, left).unwrap_or_else(PoisonError::into_inner).0;
            } else {
                sock = entry.changed.wait(sock).unwrap_or_else(PoisonError::into_inner);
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
                self.publish(id, &entry, &sock, old, 0);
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
            OPT_BIND_IFACE => {
                let Some(iface) = IfId::ALL.into_iter().find(|&i| i as i64 == val) else { return -EINVAL };
                if sock.bound { return -EINVAL; }
                sock.iface = Some(iface);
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
                Kind::Udp(Udp { remote: Some((ip, _)), .. }) => (self.link().path(sock.iface, sock.local.0, *ip).1, sock.local.1),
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

fn is_multicast(ip: [u8; 4]) -> bool {
    ip[0] & 0xf0 == 0xe0
}

impl Iface {
    fn has_address(&self) -> bool {
        self.cfg.local_ip != [0; 4]
    }

    fn is_subnet_broadcast(&self, dst: [u8; 4]) -> bool {
        if dst == [255; 4] {
            return true;
        }
        let m = u32::from_be_bytes(self.cfg.subnet_mask);
        let l = u32::from_be_bytes(self.cfg.local_ip);
        let d = u32::from_be_bytes(dst);
        // A /31 or /32 has no broadcast address (RFC 3021).
        m != 0 && !m > 1 && l != 0 && (d & m) == (l & m) && (d | m) == u32::MAX
    }

    fn is_on_link(&self, dst: [u8; 4]) -> bool {
        let m = u32::from_be_bytes(self.cfg.subnet_mask);
        let l = u32::from_be_bytes(self.cfg.local_ip);
        let d = u32::from_be_bytes(dst);
        m != 0 && l != 0 && (d & m) == (l & m)
    }

    fn emit_ipv4(&mut self, dst_mac: [u8; 6], mut frame: FrameBuf) {
        frame.0[..6].copy_from_slice(&dst_mac);
        frame.0[6..12].copy_from_slice(&self.cfg.local_mac);
        frame.0[12..14].copy_from_slice(&[8, 0]);
        self.tx.push(frame.0);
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

    /// Puts a packet on this link, or asks for its next hop's MAC first.
    fn send_ipv4(&mut self, pool: &PacketPool, now: u64, dst: [u8; 4], frame: FrameBuf) {
        if self.is_subnet_broadcast(dst) {
            self.emit_ipv4([0xFF; 6], frame);
            return;
        }
        if is_multicast(dst) {
            self.emit_ipv4([0x01, 0x00, 0x5E, dst[1] & 0x7F, dst[2], dst[3]], frame);
            return;
        }
        let next_hop = if self.is_on_link(dst) || self.cfg.gateway_ip == [0; 4] {
            dst
        } else {
            self.cfg.gateway_ip
        };
        if let Some(mac) = self.arp.lookup(next_hop, now) {
            self.emit_ipv4(mac, frame);
        } else if next_hop == self.cfg.gateway_ip && self.cfg.gateway_mac != [0; 6] {
            self.emit_ipv4(self.cfg.gateway_mac, frame);
        } else {
            self.arp.queue_pending(next_hop, frame);
            self.emit_arp(pool, 1, [0; 6], next_hop);
        }
    }

    fn input_arp(&mut self, pool: &PacketPool, now: u64, arp: &[u8]) {
        if arp.len() < 28 || arp[0..6] != [0, 1, 8, 0, 6, 4] {
            return;
        }
        let op = u16::from_be_bytes([arp[6], arp[7]]);
        let sender_mac: [u8; 6] = arp[8..14].try_into().unwrap();
        let sender_ip: [u8; 4] = arp[14..18].try_into().unwrap();
        let target_ip: [u8; 4] = arp[24..28].try_into().unwrap();
        self.arp.learn(sender_ip, sender_mac, now);
        let pending = self.arp.take_pending(sender_ip);
        for pkt in pending {
            self.emit_ipv4(sender_mac, pkt);
        }
        if op == 1 && self.has_address() && target_ip == self.cfg.local_ip {
            self.emit_arp(pool, 2, sender_mac, sender_ip);
        }
    }
}

impl Link {
    fn on(&self, iface: IfId) -> &Iface {
        &self.ifaces[iface as usize]
    }

    fn on_mut(&mut self, iface: IfId) -> &mut Iface {
        &mut self.ifaces[iface as usize]
    }

    fn is_local(&self, ip: [u8; 4]) -> bool {
        ip[0] == 127
            || self.ifaces.iter().any(|i| i.has_address() && ip == i.cfg.local_ip)
            || self.wg.as_ref().is_some_and(|w| ip == w.tunnel_ip)
    }

    fn is_broadcast(&self, ip: [u8; 4]) -> bool {
        self.ifaces.iter().any(|i| i.is_subnet_broadcast(ip))
    }

    /// Whether a packet that reached this machine from outside may carry these addresses. No
    /// other machine has one of this one's, or a loopback, multicast or broadcast source. A wire
    /// leads to its interface's address alone, a tunnel not to the loopback ones.
    fn admits(&self, origin: FrameOrigin, src: [u8; 4], dst: [u8; 4]) -> bool {
        let sender = !self.is_local(src) && !self.is_broadcast(src) && !is_multicast(src);
        match origin {
            FrameOrigin::Loopback => true,
            FrameOrigin::Tunnel => sender && dst[0] != 127,
            FrameOrigin::Wire(iface) => sender && (!self.is_local(dst) || (dst[0] != 127 && dst == self.on(iface).cfg.local_ip)),
        }
    }

    /// The first interface that is up and has an address, else the first that is up.
    fn default_iface(&self) -> IfId {
        let first = |fits: fn(&Iface) -> bool| IfId::ALL.into_iter().find(|&i| fits(self.on(i)));
        first(|i| i.up && i.has_address()).or_else(|| first(|i| i.up)).unwrap_or(IfId::Ethernet)
    }

    /// The interface for a packet to another machine: the source address's own, the only link the
    /// destination is on, or the default.
    fn egress(&self, src: [u8; 4], dst: [u8; 4]) -> IfId {
        let default = self.default_iface();
        let from = |i: &IfId| src != [0; 4] && self.on(*i).cfg.local_ip == src;
        if from(&default) { return default; }
        if let Some(own) = IfId::ALL.into_iter().find(from) { return own; }
        let mut on_link = IfId::ALL.into_iter().filter(|&i| self.on(i).up && self.on(i).is_on_link(dst));
        match (on_link.next(), on_link.next()) {
            (Some(only), None) => only,
            _ => default,
        }
    }

    /// The interface by which a socket's packets leave for `remote`, `None` when they stay in this
    /// machine or go through the tunnel, and their source address. The socket is bound to `iface`
    /// and `ip`, or not (zero).
    fn path(&self, iface: Option<IfId>, ip: [u8; 4], remote: [u8; 4]) -> (Option<IfId>, [u8; 4]) {
        // Broadcast and multicast packets stay on a link, never in the tunnel.
        let tunnel = self.wg.as_ref().filter(|w| iface.is_none() && !self.is_broadcast(remote) && !is_multicast(remote) && w.matches_route(remote));
        let via = if self.is_local(remote) || tunnel.is_some() { None } else { iface.or_else(|| Some(self.egress(ip, remote))) };
        let source = if ip != [0; 4] {
            ip
        } else if remote[0] == 127 {
            [127, 0, 0, 1]
        } else if let Some(wg) = tunnel {
            wg.tunnel_ip
        } else {
            self.on(via.or(iface).unwrap_or_else(|| self.default_iface())).cfg.local_ip
        };
        (via, source)
    }

    fn mss_for(&self, via: Option<IfId>, dst: [u8; 4]) -> usize {
        if via.is_none() && self.wg.as_ref().is_some_and(|w| w.matches_route(dst)) {
            WG_MTU - 40
        } else {
            MSS
        }
    }

    fn wg_rand64(&mut self) -> [u8; 64] {
        self.wg_rand_counter = self.wg_rand_counter.wrapping_add(1);
        let mut input = [0u8; 51];
        input[..32].copy_from_slice(&self.seed);
        input[32..40].copy_from_slice(&self.wg_rand_counter.to_le_bytes());
        input[40..48].copy_from_slice(&self.now.to_le_bytes());
        let mut out = [0u8; 64];
        for (half, label) in out.chunks_exact_mut(32).zip([b"wg0", b"wg1"]) {
            input[48..].copy_from_slice(label);
            half.copy_from_slice(&crate::crypto::sha256(&input));
        }
        out
    }

    fn current_utc_ns() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs().saturating_mul(1_000_000_000).saturating_add(u64::from(d.subsec_nanos())))
            .unwrap_or(0)
    }

    /// Runs `call` on the WireGuard device, if there is one, and does what it asks for.
    fn with_wg(&mut self, net: &NetStack, call: impl FnOnce(&mut WireGuardDevice, &[u8; 64], &mut WgOutput<'_>)) {
        if self.wg.is_none() { return; }
        let rand = self.wg_rand64();
        let Some(wg) = &mut self.wg else { return };
        let wg_port = wg.listen_port;
        let mut actions = std::mem::take(&mut self.wg_actions);
        call(wg, &rand, &mut WgOutput { actions: &mut actions, buffer: &mut || net.pool.frame(0).0 });
        for act in actions.drain(..) {
            match act {
                WgAction::SendUdp { dst_ip, dst_port, payload } => {
                    let via = self.egress([0; 4], dst_ip);
                    let src = self.on(via).cfg.local_ip;
                    let mut frame = net.pool.frame(42).udp((src, wg_port), (dst_ip, dst_port), &payload);
                    frame.ipv4(src, dst_ip, IP_PROTO_UDP, net.ident.fetch_add(1, Ordering::Relaxed) as u16);
                    net.pool.recycle(payload);
                    self.send_ip(net, Some(via), src, dst_ip, frame);
                }
                WgAction::DeliverInnerIp(packet) => self.tunnel_rx.push_back(packet),
            }
        }
        self.wg_actions = actions;
    }

    /// Sends a packet by `via`, or where `path` leads without one.
    fn send_ip(&mut self, net: &NetStack, via: Option<IfId>, src: [u8; 4], dst: [u8; 4], mut frame: FrameBuf) {
        let now = self.now;
        if let (Some(via), _) = self.path(via, src, dst) {
            self.on_mut(via).send_ipv4(&net.pool, now, dst, frame);
        } else if self.is_local(dst) {
            frame.0[12..14].copy_from_slice(&[8, 0]);
            self.loopback.push_back(frame);
        } else {
            self.with_wg(net, |wg, rand, out| wg.encapsulate_into(&frame.0[14..], now, Self::current_utc_ns(), rand, out));
            net.pool.recycle(frame.0);
        }
    }
}

impl NetStack {
    fn route(&self, mut frame: FrameBuf, via: Option<IfId>, src: [u8; 4], dst: [u8; 4], proto: u8) {
        frame.ipv4(src, dst, proto, self.ident.fetch_add(1, Ordering::Relaxed) as u16);
        let mut link = self.link();
        link.now = self.now() / MS;
        link.send_ip(self, via, src, dst, frame);
    }

    /// Answers can bring answers without end: what is left after a fair share waits for the
    /// next service pass, which `poll_timers_ns` asks for.
    fn run_loopback(&self) {
        for _ in 0..LOOPBACK_BUDGET {
            let mut link = self.link();
            if let Some(frame) = link.loopback.pop_front() {
                drop(link);
                self.input(&frame.0, FrameOrigin::Loopback);
                self.pool.recycle(frame.0);
            } else if let Some(packet) = link.tunnel_rx.pop_front() {
                drop(link);
                self.input_ipv4(&packet, FrameOrigin::Tunnel);
                self.pool.recycle(packet);
            } else {
                break;
            }
        }
    }

    fn input(&self, f: &[u8], origin: FrameOrigin) {
        if f.len() < 14 {
            return;
        }
        match ([f[12], f[13]], origin) {
            ([0x08, 0x06], FrameOrigin::Wire(iface)) => {
                self.link().on_mut(iface).input_arp(&self.pool, self.now() / MS, &f[14..]);
            }
            ([0x08, 0x00], _) => self.input_ipv4(&f[14..], origin),
            _ => {}
        }
    }

    /// Queues a datagram on one socket, unless its address, groups, peer or queue refuse it.
    /// False when the socket uses another interface.
    fn queue_udp(&self, id: u32, entry: &Socket, origin: FrameOrigin, from: Addr, dst: [u8; 4], mcast: bool, payload: &[u8]) -> bool {
        let mut sock = entry.lock();
        if sock.iface.is_some() && sock.iface != origin.iface() && origin != FrameOrigin::Loopback { return false; }
        let old = sock.events();
        let ip = sock.local.0;
        let Kind::Udp(udp) = &mut sock.kind else { return true };
        if mcast && ip != [0; 4] && ip != dst && !udp.multicast_groups.contains(&dst) { return true; }
        if udp.remote.is_some_and(|r| r != from) { return true; }
        let stored: &[u8] = if payload.is_empty() { &[0] } else { payload };
        if udp.rx.len() + stored.len() > udp.queue_cap { return true; }
        udp.rx.extend(stored.iter().copied());
        // The validated UDP length is a u16 and includes the header.
        udp.queue.push_back((from, payload.len() as u16));
        self.publish(id, entry, &sock, old, POLLIN);
        true
    }

    fn input_ipv4(&self, ip: &[u8], origin: FrameOrigin) {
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
        let sum = if ip[9] == IP_PROTO_ICMP { checksum(&[l4]) } else { l4_checksum(src, dst, ip[9], l4) };
        if !no_udp_checksum && sum != 0 {
            return;
        }
        let mut link = self.link();
        if !link.admits(origin, src, dst) {
            return;
        }
        let local = link.is_local(dst);
        match ip[9] {
            IP_PROTO_TCP if local && l4.len() >= 20 => {
                drop(link);
                self.tcp_input(src, dst, l4, origin);
            }
            IP_PROTO_ICMP if local && src != [0; 4] && l4.len() >= 8 && l4[..2] == [8, 0] => {
                drop(link);
                let mut answer = self.pool.frame(34);
                answer.0.extend_from_slice(l4);
                answer.0[34] = 0;
                answer.0[36..38].fill(0);
                let sum = checksum(&[&answer.0[34..]]);
                answer.0[36..38].copy_from_slice(&sum.to_be_bytes());
                self.route(answer, origin.iface(), dst, src, IP_PROTO_ICMP);
            }
            IP_PROTO_ICMP if local && l4.len() >= 36 && l4[..2] == [3, 4] => {
                drop(link);
                self.too_big(&l4[8..], usize::from(u16::from_be_bytes([l4[6], l4[7]])));
            }
            IP_PROTO_UDP if l4.len() >= 8 => {
                let bcast = origin.iface().map_or_else(|| link.is_broadcast(dst), |i| link.on(i).is_subnet_broadcast(dst));
                let mcast = is_multicast(dst);
                if !local && !bcast && !mcast { return; }
                let sport = u16::from_be_bytes([l4[0], l4[1]]);
                let dport = u16::from_be_bytes([l4[2], l4[3]]);
                let len = usize::from(u16::from_be_bytes([l4[4], l4[5]]));
                if len < 8 || len > l4.len() { return; }
                if origin != FrameOrigin::Tunnel && local && link.wg.as_ref().is_some_and(|w| w.listen_port == dport) {
                    let now = self.now() / MS;
                    link.now = now;
                    link.with_wg(self, |wg, rand, out| wg.on_udp_into((src, sport), &l4[8..len], now, Link::current_utc_ns(), rand, out));
                    return;
                }
                drop(link);
                let table = self.read_table();
                let (from, payload) = ((src, sport), &l4[8..len]);
                if (mcast || local) && dport == crate::dns::MDNS_PORT {
                    // Every socket on the shared port hears the group, and what is sent to this
                    // machine alone: only its reader knows whose question or answer it is.
                    let owners = |at| table.udp.get(&at).map_or(&[][..], Vec::as_slice);
                    let owners = if mcast { [table.ports.get(&(false, dport)).map_or(&[][..], Vec::as_slice), &[]] }
                        else { [owners((dst, dport)), owners(([0; 4], dport))] };
                    let shared: Vec<_> = owners.into_iter().flatten().filter_map(|&id| Some((id, table.get(id)?))).collect();
                    drop(table);
                    for (id, entry) in &shared { self.queue_udp(*id, entry, origin, from, dst, mcast, payload); }
                    return;
                }
                // The first of them that uses this interface decides.
                let owners = [table.udp.get(&(dst, dport)), table.udp.get(&([0; 4], dport)),
                    if bcast || mcast { table.ports.get(&(false, dport)) } else { None }];
                owners.into_iter().flatten().flatten()
                    .any(|&id| table.get(id).is_some_and(|entry| self.queue_udp(id, &entry, origin, from, dst, mcast, payload)));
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
    fn segment(&self, via: Option<IfId>, local: Addr, remote: Addr, packet: Segment<Option<(&VecDeque<u8>, usize, usize)>>) {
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
            assert!(n <= ring.len() && offset <= ring.len() - n, "TCP payload outside the send ring");
            let (first, second) = ring_slices(ring, offset, n);
            f.extend_from_slice(first);
            if !second.is_empty() {
                f.extend_from_slice(second);
            }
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
        self.route(frame, via, local.0, remote.0, IP_PROTO_TCP);
    }

    fn syn(&self, local: Addr, tcp: &mut Tcp) {
        let active = tcp.state == TcpState::SynSent;
        let mss = self.link().mss_for(tcp.via, tcp.remote.0);
        let options = Options {
            mss: Some(mss), scale: (active || tcp.peer_scale.is_some()).then_some(WINDOW_SCALE),
            sack: active || tcp.sack, ..Options::default()
        };
        // RFC 7323: the field in both SYNs is always unscaled.
        tcp.adv_wnd = u16::MAX as usize;
        self.segment(tcp.via, local, tcp.remote, Segment {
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
        self.segment(tcp.via, local, tcp.remote, Segment {
            seq: tcp.snd_nxt, ack: tcp.rcv_nxt, flags: TCP_ACK, window: tcp.advertise(), options, data: None,
        });
    }

    fn data(&self, local: Addr, tcp: &mut Tcp, seq: u32, n: usize, flags: u8) {
        let offset = seq.wrapping_sub(tcp.snd_una) as usize;
        let packet = Segment {
            seq, ack: tcp.rcv_nxt, flags: flags | TCP_ACK, window: tcp.advertise(),
            options: Options::default(), data: (n != 0).then_some((&tcp.tx, offset, n)),
        };
        self.segment(tcp.via, local, tcp.remote, packet);
    }

    fn rst(&self, via: Option<IfId>, local: Addr, remote: Addr, seq: u32, ack: Option<u32>) {
        self.segment(via, local, remote, Segment {
            seq, ack: ack.unwrap_or(0), flags: if ack.is_some() { TCP_RST | TCP_ACK } else { TCP_RST },
            window: 0, options: Options::default(), data: None,
        });
    }

    fn reset(&self, sock: &mut Sock, error: i32) {
        let local = sock.local;
        let tcp = sock.tcp_mut().unwrap();
        if matches!(tcp.state, TcpState::SynRcvd) || tcp.synchronized() {
            self.rst(tcp.via, local, tcp.remote, tcp.snd_nxt, Some(tcp.rcv_nxt));
        }
        sock.abort(error);
    }

    fn retransmit(&self, local: Addr, tcp: &mut Tcp, reason: Loss) {
        if let Some(block) = tcp.congestion.retransmit(self.now(), tcp.snd_nxt, reason) {
            if matches!(reason, Loss::Fast | Loss::Rack) {
                self.incidents().fast_retransmits += 1;
            }
            // Sent before the path's segment size shrank, it goes again in pieces.
            for at in (0..block.len()).step_by(tcp.peer_mss) {
                self.data(local, tcp, block.start.wrapping_add(at as u32), (block.len() - at).min(tcp.peer_mss), 0);
            }
        }
    }

    /// A router dropped a segment longer than the next link takes, `mtu` bytes with the headers
    /// (0 from an old one). `quoted` is how the segment began (RFC 1191).
    fn too_big(&self, quoted: &[u8], mtu: usize) {
        let ihl = usize::from(quoted[0] & 0x0F) * 4;
        if quoted[0] >> 4 != 4 || ihl < 20 || quoted[9] != IP_PROTO_TCP { return; }
        let Some(&[s0, s1, d0, d1, q0, q1, q2, q3]) = quoted.get(ihl..ihl + 8) else { return };
        let local = (quoted[12..16].try_into().unwrap(), u16::from_be_bytes([s0, s1]));
        let remote = (quoted[16..20].try_into().unwrap(), u16::from_be_bytes([d0, d1]));
        let Some(&id) = self.read_table().connections.get(&(local, remote)) else { return };
        let Some(entry) = self.socket(id) else { return };
        let mut sock = entry.lock();
        if sock.retired || sock.local != local { return; }
        let old = sock.events();
        let Some(tcp) = sock.tcp_mut().filter(|t| t.remote == remote && t.synchronized()) else { return };
        // Whoever cannot see the connection cannot name a segment under way.
        let seq = u32::from_be_bytes([q0, q1, q2, q3]);
        let mss = mtu.saturating_sub(40).max(LEAST_MSS);
        if !seq_le(tcp.snd_una, seq) || !seq_lt(seq, tcp.snd_nxt) || mss >= tcp.peer_mss { return; }
        tcp.peer_mss = mss;
        self.retransmit(local, tcp, Loss::Timeout);
        self.publish(id, &entry, &sock, old, 0);
    }

    fn output(&self, local: Addr, tcp: &mut Tcp, probe: bool) {
        if !tcp.synchronized() { return; }
        let now = self.now();
        let paced = tcp.pace_ns.take();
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
                (link.is_local(tcp.remote.0), link.on(tcp.via.unwrap_or_else(|| link.default_iface())).cfg.link_speed_mbps)
            };
            if !loopback && now < tcp.congestion.next_tx_ns {
                tcp.pace_ns = Some(tcp.congestion.next_tx_ns);
                return;
            }
            // A fresh flight can leave together. Charge every byte to the
            // send clock so a long transfer keeps its pacing after the burst.
            // While data is on its way that clock runs on, and a late wake sends
            // every segment that has come due.
            let mut scheduled = paced.or((sent > 0).then_some(tcp.congestion.next_tx_ns));
            let burst = if scheduled.is_none() && !loopback { INITIAL_BURST } else { 1 };
            let bytes = unsent.min(room);
            let mut written = 0;
            while written < bytes
                && (written < burst * tcp.peer_mss || (!loopback && tcp.congestion.next_tx_ns <= now)) {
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
    fn tcp_input(&self, src: [u8; 4], dst: [u8; 4], t: &[u8], origin: FrameOrigin) {
        let remote = (src, u16::from_be_bytes([t[0], t[1]]));
        let local = (dst, u16::from_be_bytes([t[2], t[3]]));
        let off = usize::from(t[12] >> 4) * 4;
        if off < 20 || off > t.len() || local == remote || src == [0; 4] { return; }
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
            // Two networks may give this machine the same address.
            if sock.retired || sock.tcp().unwrap().via != origin.iface() { return; }
            let old = sock.events();
            let before = sock.tcp().unwrap();
            let (handshake, ready, unacked) = (before.state == TcpState::SynRcvd, before.ready, before.tx.len());
            self.tcp_segment(&mut sock, packet, origin == FrameOrigin::Loopback);
            let tcp = sock.tcp().unwrap();
            let edges = if tcp.ready > ready { POLLIN } else { 0 } | if tcp.tx.len() < unacked { POLLOUT } else { 0 };
            self.publish(id, &entry, &sock, old, edges);
            let parent = tcp.parent.filter(|_| handshake && tcp.state == TcpState::Established);
            let ended = tcp.state == TcpState::Closed;
            drop(sock);
            if let Some(parent) = parent {
                let table = self.read_table();
                if let Some(listener) = table.get(parent) {
                    let mut data = listener.lock();
                    let old = data.events();
                    if let Some((tcp, at)) = data.tcp_mut().and_then(|t| t.half_open.iter().position(|&c| c == id).map(|at| (t, at))) {
                        if table.get(id).is_some_and(|s| Arc::ptr_eq(&s, &entry)) {
                            tcp.half_open.remove(at);
                            tcp.accept_q.push_back(id);
                            self.publish(parent, &listener, &data, old, POLLIN);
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
            self.rst(origin.iface(), local, remote, ack, None);
            return;
        }
        let mut table = self.write_table();
        if table.connections.contains_key(&(local, remote)) { return; }
        let listener = table.listeners.get(&local).or_else(|| table.listeners.get(&([0; 4], local.1))).copied();
        let hears = |id: &u32| table.get(*id).is_some_and(|l| {
            let iface = l.lock().iface;
            iface.is_none() || iface == origin.iface() || origin == FrameOrigin::Loopback
        });
        let Some(parent) = listener.filter(|_| flags & TCP_SYN != 0).filter(hears) else {
            drop(table);
            let len = data.len() as u32 + u32::from(flags & TCP_SYN != 0) + u32::from(flags & TCP_FIN != 0);
            self.rst(origin.iface(), local, remote, 0, Some(seq.wrapping_add(len)));
            return;
        };
        let entry = table.get(parent).unwrap();
        let mut listener = entry.lock();
        let queue = listener.tcp_mut().unwrap();
        if queue.accept_q.len() >= queue.backlog { return; }
        // A flood of handshakes nobody completes pushes out its own.
        if queue.half_open.len() >= HALF_OPEN_MAX {
            let oldest = queue.half_open.pop_front().unwrap();
            if let Some(connection) = table.get(oldest) {
                let mut data = connection.lock_nested(&table);
                data.tcp_mut().unwrap().parent = None;
                data.abort(0);
                table.unlink(oldest, &mut data);
                self.timers().set(oldest, None);
            }
        }
        let mut tcp = Tcp::new(&self.rx_total);
        tcp.state = TcpState::SynRcvd;
        tcp.remote = remote;
        tcp.via = origin.iface();
        tcp.iss = self.isn();
        tcp.snd_una = tcp.iss;
        tcp.snd_nxt = tcp.iss.wrapping_add(1);
        tcp.snd_wnd = u32::from(window);
        tcp.peer_mss = options.mss.unwrap_or(536).clamp(64, self.link().mss_for(tcp.via, remote.0));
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
            kind: Kind::Tcp(Box::new(tcp)), local, iface: None, bound: false, reuse: false,
            user_open: false, error: 0, retired: false,
        });
        queue.half_open.push_back(id);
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
                if flags & TCP_RST == 0 { self.rst(tcp.via, local, tcp.remote, ack, None); }
                return;
            }
            if flags & TCP_RST != 0 {
                if ack_ok { sock.abort(ECONNREFUSED); }
                return;
            }
            if flags & TCP_SYN == 0 || !ack_ok { return; }
            tcp.rcv_nxt = seq.wrapping_add(1);
            tcp.peer_mss = options.mss.unwrap_or(536).clamp(64, self.link().mss_for(tcp.via, tcp.remote.0));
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
            // Only the SYN it answered comes again because the answer was lost.
            if tcp.state == TcpState::SynRcvd && flags & TCP_ACK == 0 && seq.wrapping_add(1) == tcp.rcv_nxt {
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
        tcp.heard_ns = now;
        tcp.unanswered = 0;
        let window = u32::from(window) << tcp.peer_scale.unwrap_or(0);
        if tcp.state == TcpState::SynRcvd {
            if ack != tcp.snd_nxt || seq != tcp.rcv_nxt {
                self.rst(tcp.via, local, tcp.remote, ack, None);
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
            if link.wg.is_some() { link.now = now / MS; }
            link.with_wg(self, |wg, rand, out| wg.poll_timers_into(now / MS, Link::current_utc_ns(), rand, out));
        }
        loop {
            let next = self.timers().heap.first().copied();
            let Some((at, id)) = next.filter(|&(at, _)| at <= now) else { break };
            let Some(entry) = self.socket(id) else { continue };
            let mut sock = entry.lock();
            if sock.retired { continue; }
            if sock.tcp().and_then(Tcp::next_deadline) != Some(at) {
                // Without this a stale entry would come up again for ever.
                self.timers().set(id, sock.tcp());
                continue;
            }
            let old = sock.events();
            self.timer(&mut sock, now);
            self.publish(id, &entry, &sock, old, 0);
            let ended = sock.tcp().unwrap().state == TcpState::Closed;
            drop(sock);
            if ended { self.reap(id, &entry); }
        }
        self.run_loopback();
        if !self.link().loopback.is_empty() { return 0; }
        let next = self.timers().heap.first().map_or(1000 * MS, |(at, _)| at.saturating_sub(now));
        self.pool.trim(now).map_or(next, |at| next.min(at.saturating_sub(now)))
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
                    if tcp.retries > if tcp.state == TcpState::SynRcvd { SYN_ACK_RETRIES } else { MAX_RETRIES } {
                        self.reset(sock, ETIMEDOUT);
                        return;
                    }
                    tcp.rto = (tcp.rto * 2).min(RTO_MAX_NS);
                    tcp.deadline = Some(now + tcp.rto);
                    self.syn(local, tcp);
                }
                _ if tcp.synchronized() => {
                    let closed = tcp.snd_wnd == 0;
                    if closed {
                        // A peer that keeps its window shut answers each probe; one that is
                        // gone does not. After a close nobody waits for either for long.
                        tcp.unanswered += 1;
                        let since = tcp.orphaned_ns.map(|at| at.max(tcp.zero_since.unwrap_or(at)));
                        if tcp.unanswered > MAX_RETRIES || since.is_some_and(|at| now.saturating_sub(at) >= ORPHAN_ZERO_NS) {
                            self.reset(sock, ETIMEDOUT);
                            return;
                        }
                    } else {
                        tcp.retries += 1;
                        if tcp.retries > MAX_RETRIES {
                            self.reset(sock, ECONNRESET);
                            return;
                        }
                        // The path may drop long segments without a word.
                        match tcp.retries {
                            3 => tcp.peer_mss = tcp.peer_mss.min(TUNNELED_MSS),
                            5 => tcp.peer_mss = tcp.peer_mss.min(LEAST_MSS),
                            _ => {}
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
        } else if tcp.keep_alive_at().is_some_and(|at| at <= now) {
            if tcp.unanswered >= KEEP_PROBES {
                self.reset(sock, ETIMEDOUT);
                return;
            }
            tcp.unanswered += 1;
            // A sequence number the peer has already: it answers with an ACK (RFC 9293 3.8.4).
            self.data(local, tcp, tcp.snd_nxt.wrapping_sub(1), 0, 0);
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
        let mut tcp = Tcp::new(&Arc::default());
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

    fn wrapped_ring() -> VecDeque<u8> {
        let mut ring = VecDeque::with_capacity(8);
        ring.extend(b"fgh");
        for &byte in b"edcba" { ring.push_front(byte); }
        assert_eq!(ring.as_slices(), (&b"abcde"[..], &b"fgh"[..]));
        ring
    }

    #[test]
    fn wrapped_send_ring_ranges_reuse_one_frame() {
        let (a, b) = stacks();
        let local = (a.config().local_ip, 7000);
        let mut tcp = Tcp::new(&Arc::default());
        tcp.remote = (b.config().local_ip, 7001);
        tcp.snd_una = u32::MAX - 3;
        tcp.tx = wrapped_ring();
        let mut tx = RawTx::default();
        let mut frames = 0;
        for offset in 0..=tcp.tx.len() {
            for n in 0..=tcp.tx.len() - offset {
                let seq = tcp.snd_una.wrapping_add(offset as u32);
                a.data(local, &mut tcp, seq, n, 0);
                assert!(a.flush_tx(&mut tx, 1 << 20, |f| {
                    frames += 1;
                    assert_eq!(&f[54..], &b"abcdefgh"[offset..offset + n]);
                    assert_eq!(l4_checksum(local.0, tcp.remote.0, IP_PROTO_TCP, &f[34..]), 0);
                    0
                }));
            }
        }
        assert_eq!(frames, 45);
        assert_eq!(a.pool.allocations.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[should_panic(expected = "TCP payload outside the send ring")]
    fn send_ring_rejects_a_range_past_the_end() {
        let (a, _) = stacks();
        let mut tcp = Tcp::new(&Arc::default());
        tcp.tx = wrapped_ring();
        a.data((a.config().local_ip, 7000), &mut tcp, 7, 2, 0);
    }

    #[test]
    fn wrapped_receive_ring_peeks_and_drains_only_the_requested_bytes() {
        let (a, client, _, _, _) = connected();
        {
            let entry = a.socket(client).unwrap();
            let mut sock = entry.lock();
            let tcp = sock.tcp_mut().unwrap();
            tcp.rx = wrapped_ring();
            tcp.ready = tcp.rx.len();
            tcp.adv_wnd = tcp.window();
        }
        let mut from = (0, 0);
        let mut out = [0; 8];
        assert_eq!(a.recv_with_window_update(client, &mut out[..6], MSG_PEEK, &mut from, || panic!("peek")), 6);
        assert_eq!(&out[..6], b"abcdef");
        assert_eq!(a.recv_with_window_update(client, &mut out[..3], 0, &mut from, || panic!("small read")), 3);
        assert_eq!(&out[..3], b"abc");
        out.fill(0);
        assert_eq!(a.recv(client, &mut out, 0, &mut from), 5);
        assert_eq!(&out, b"defgh\0\0\0");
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
        let mut tcp = Tcp::new(&Arc::default());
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
    fn a_late_clock_still_fills_the_link() {
        // A busy machine runs the send clock ten segments late every time.
        const WAKE_NS: u64 = 1_200_000;
        let (a, client, b, server, _) = connected();
        a.set_link_speed(100);
        let data: Vec<u8> = (0..1 << 20).map(|i: u32| (i / 7) as u8).collect();
        let start = a.now();
        assert_eq!(a.send(client, &data, None), data.len() as isize);
        let (mut frames, mut acks) = (Vec::new(), Vec::new());
        let mut got = Vec::new();
        let mut buf = vec![0; 64 << 10];
        let mut at = start;
        while got.len() < data.len() {
            a.take_tx(&mut frames);
            assert!(frames.len() <= 1 + congestion::LATE_NS.div_ceil(123_040) as usize, "{} segments at once", frames.len());
            at += WAKE_NS;
            assert!(at - start < 1_000_000_000, "{} bytes in {} ms", got.len(), (at - start) / MS);
            b.poll_timers_ns(at);
            for frame in frames.drain(..) {
                b.receive_frame(&frame, at);
            }
            b.finish_rx_batch();
            while let n @ 1.. = b.recv(server, &mut buf, 0, &mut (0, 0)) {
                got.extend_from_slice(&buf[..n as usize]);
            }
            b.take_tx(&mut acks);
            a.advance_clock(at);
            for ack in acks.drain(..) {
                a.receive_frame(&ack, at);
            }
            a.poll_timers_ns(at);
        }
        assert!(got == data);
        let wire = data.len().div_ceil(MSS) as u64 * 123_040;
        eprintln!("1 MiB in {} us, {} us on the wire", (at - start) / 1000, wire / 1000);
        assert!(at - start < wire * 5 / 4);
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
    fn the_ready_hook_hears_what_is_new_and_every_arrival() {
        std::thread_local!(static HEARD: std::cell::RefCell<Vec<(u32, i16)>> = const { std::cell::RefCell::new(Vec::new()) });
        fn hook(id: u32, events: i16) { HEARD.with_borrow_mut(|h| h.push((id, events))); }
        let heard = || HEARD.take();
        let (a, client, b, server, mut wire) = connected();
        for stack in [&a, &b] { assert!(stack.set_ready_hook(hook)); }
        assert!(!a.set_ready_hook(hook));
        let mut lossless = |a: &NetStack, b: &NetStack| for _ in 0..4 { wire.round(a, b, &mut |_, _| false); };
        for text in [b"one", b"two"] {
            assert_eq!(a.send(client, text, None), 3);
            lossless(&a, &b);
        }
        let (arrived, room): (Vec<_>, Vec<_>) = heard().into_iter().partition(|&(id, events)| (id, events) == (server, POLLIN));
        assert_eq!(arrived.len(), 2, "bytes on top of unread ones are an arrival too");
        assert!(!room.is_empty() && room.iter().all(|&news| news == (client, POLLOUT)), "an ACK frees room: {room:?}");
        assert_eq!(b.recv(server, &mut [0; 8], 0, &mut (0, 0)), 6);
        assert_eq!(a.shutdown(client, 1), 0);
        lossless(&a, &b);
        assert_eq!(heard(), [(server, POLLIN | POLLRDHUP)]);
        assert_eq!(b.poll_events(server, POLLIN), POLLIN, "asked for only");
        assert_eq!(b.poll_events(server, POLLIN | POLLRDHUP), POLLIN | POLLRDHUP);

        // The address goes: an error, a hangup, and the end of both directions.
        b.reconfigure(NetConfig { local_ip: [10, 0, 2, 77], ..b.config() });
        assert_eq!(heard(), [(server, POLLERR | POLLHUP)]);

        let udp = a.open(2, SOCK_DGRAM, 0) as u32;
        assert_eq!(a.bind(udp, 0, 4000), 0);
        for _ in 0..2 { assert_eq!(a.send(udp, b"x", Some((addr([127, 0, 0, 1]), 4000))), 1); }
        assert_eq!(heard(), [(udp, POLLIN), (udp, POLLIN)]);
        assert_eq!(a.close(udp), 0);
        assert_eq!(heard(), [(udp, POLLERR | POLLHUP)]);

        // A second connection on top of one nobody accepted yet.
        let listener = a.open(2, SOCK_STREAM, 0) as u32;
        assert_eq!((a.bind(listener, 0, 4001), a.listen(listener, 4)), (0, 0));
        for _ in 0..2 {
            let id = a.open(2, SOCK_STREAM, 0) as u32;
            assert_eq!(a.connect(id, addr([127, 0, 0, 1]), 4001), 0);
        }
        assert_eq!(heard().into_iter().filter(|&(id, _)| id == listener).collect::<Vec<_>>(), [(listener, POLLIN); 2]);

        // A panic's clean-up ends connections too.
        let (a, client, _b, _, _) = connected();
        assert!(a.set_ready_hook(hook));
        a.recover();
        assert_eq!(heard(), [(client, POLLIN | POLLRDHUP | POLLERR | POLLHUP)]);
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
        let mut updates = 0;
        assert_eq!(b.recv_with_window_update(server, &mut bytes, 0, &mut (0, 0), || {
            assert!(b.socket(server).unwrap().data.try_lock().is_ok());
            updates += 1;
        }), RX_CAP as isize);
        assert_eq!(updates, 1);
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
            b.segment(tcp.via, local, tcp.remote, Segment {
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
    fn wrapped_udp_peek_and_truncation_keep_the_next_datagram() {
        let (a, b) = stacks();
        let id = b.open(AF_INET, SOCK_DGRAM, 0) as u32;
        let (first, second) = (a.config().local_ip, b.config().local_ip);
        {
            let entry = b.socket(id).unwrap();
            let mut sock = entry.lock();
            let Kind::Udp(udp) = &mut sock.kind else { unreachable!() };
            udp.rx = wrapped_ring();
            udp.queue.push_back(((first, 7000), 7));
            udp.queue.push_back(((second, 7001), 1));
        }
        let mut from = (0, 0);
        let mut out = [0; 8];
        assert_eq!(b.recv(id, &mut out, MSG_PEEK, &mut from), 7);
        assert_eq!(&out, b"abcdefg\0");
        assert_eq!(from, (addr(first), 7000));
        out.fill(0);
        assert_eq!(b.recv_with_window_update(id, &mut out[..6], 0, &mut from, || panic!("datagram")), 6);
        assert_eq!(&out, b"abcdef\0\0");
        assert_eq!(b.recv(id, &mut out, 0, &mut from), 1);
        assert_eq!(out[0], b'h');
        assert_eq!(from, (addr(second), 7001));
    }

    #[test]
    fn tiny_udp_datagrams_share_the_byte_budget_and_reuse_storage() {
        let (a, b) = stacks();
        let id = b.open(AF_INET, SOCK_DGRAM, 0) as u32;
        assert_eq!(b.set_opt(id, OPT_RCVBUF, UDP_QUEUE_MIN as i64), 0);
        let entry = b.socket(id).unwrap();
        let (src, dst) = (a.config().local_ip, b.config().local_ip);
        let send = |port, data: &[u8]| b.queue_udp(id, &entry, FrameOrigin::Wire(IfId::Ethernet), (src, port), dst, false, data);
        let capacity = || {
            let sock = entry.lock();
            let Kind::Udp(udp) = &sock.kind else { unreachable!() };
            (udp.queue.capacity(), udp.rx.capacity())
        };
        let mut from = (0, 0);
        let mut out = [0; 1];
        let mut high_water = None;
        for _ in 0..2 {
            for port in 0..16 { send(port, if port % 2 == 0 { b"" } else { b"x" }); }
            for _ in 0..3 { send(7000, &[7; 1360]); }
            send(7001, b""); // 16 + 3 * 1360 already fills the 4 KiB budget.
            let full = *high_water.get_or_insert(capacity());
            assert_eq!(b.poll_events(id, POLLIN), POLLIN);
            assert_eq!(b.recv(id, &mut out, MSG_PEEK, &mut from), 0);
            for port in 0..16 {
                assert_eq!(b.recv(id, &mut out, 0, &mut from), (port % 2) as isize);
                assert_eq!(from, (addr(src), port));
                if port % 2 != 0 { assert_eq!(out[0], b'x'); }
            }
            for _ in 0..3 {
                assert_eq!(b.recv(id, &mut [], 0, &mut from), 0);
                assert_eq!(from, (addr(src), 7000));
            }
            assert_eq!(b.recv(id, &mut out, 0, &mut from), -EAGAIN as isize);
            assert_eq!(b.poll_events(id, POLLIN), 0);
            assert_eq!(capacity(), full);
        }
        assert_eq!(b.pool.allocations.load(Ordering::Relaxed), 0);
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

        // The host's responder and an app's share the mDNS port: both hear the group and what
        // is sent to this machine alone, until one closes.
        let second = b.open(2, 2, 0) as u32;
        assert_eq!(b.bind(second, 0, 5353), 0);
        assert_eq!(b.set_opt(second, OPT_ADD_MEMBERSHIP, i64::from(addr([224, 0, 0, 251]))), 0);
        b.on_rx_frame(&frames[0], wire.now, &mut reply_tx);
        for id in [mb, second] {
            let n = b.recv(id, &mut buf, 0, &mut from);
            assert_eq!(&buf[..n as usize], b"mdns-ping");
            assert!(b.recv(id, &mut buf, 0, &mut from) < 0, "one copy each");
        }
        for owners in [&[mb, second][..], &[second]] {
            assert_eq!(a.send(ua, b"unicast", Some((addr([192, 0, 2, 20]), 5353))), 7);
            wire.round(&a, &b, &mut |_, _| false);
            for &id in owners {
                let n = b.recv(id, &mut buf, 0, &mut from);
                assert_eq!(&buf[..n as usize], b"unicast");
                assert!(b.recv(id, &mut buf, 0, &mut from) < 0, "one copy each");
            }
            b.close(mb);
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

    const LAN_A: [u8; 4] = [10, 0, 2, 15];
    const LAN_B: [u8; 4] = [10, 0, 2, 2];

    /// A frame as a hostile neighbour would write it, with valid checksums.
    fn forged(from: Addr, to: Addr, seq: u32, ack: u32, flags: u8, window: u16, data: &[u8]) -> Vec<u8> {
        let mut f = FrameBuf(vec![0; 54]);
        f.0.extend_from_slice(data);
        let t = &mut f.0[34..];
        t[..2].copy_from_slice(&from.1.to_be_bytes());
        t[2..4].copy_from_slice(&to.1.to_be_bytes());
        t[4..8].copy_from_slice(&seq.to_be_bytes());
        t[8..12].copy_from_slice(&ack.to_be_bytes());
        t[12] = 5 << 4;
        t[13] = flags;
        t[14..16].copy_from_slice(&window.to_be_bytes());
        let sum = l4_checksum(from.0, to.0, IP_PROTO_TCP, t);
        t[16..18].copy_from_slice(&sum.to_be_bytes());
        f.ipv4(from.0, to.0, IP_PROTO_TCP, 1);
        f.0[12] = 8;
        f.0
    }

    fn listening(net: &NetStack, port: u16, backlog: i32) -> u32 {
        let id = net.open(2, 1, 0) as u32;
        assert_eq!((net.bind(id, 0, port), net.listen(id, backlog)), (0, 0));
        id
    }

    fn sent(net: &NetStack) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        net.take_tx(&mut out);
        out
    }

    fn with_tcp<R>(net: &NetStack, id: u32, f: impl FnOnce(&mut Tcp) -> R) -> R {
        f(net.socket(id).unwrap().lock().tcp_mut().unwrap())
    }

    #[test]
    fn the_wire_cannot_claim_this_machines_addresses() {
        let (a, _) = stacks();
        listening(&a, 8790, 4);
        let lo = [127, 0, 0, 1];
        let ours = (LAN_A, 8790);
        for (from, to) in [
            (ours, ours), ((lo, 8790), (lo, 8790)), ((lo, 5), ours), ((LAN_B, 5), (lo, 8790)), ((LAN_A, 5), ours),
            (([224, 0, 0, 1], 5), ours), (([255; 4], 5), ours), (([10, 0, 2, 255], 5), ours), (([0; 4], 5), ours),
        ] {
            a.receive_frame(&forged(from, to, 1, 0, TCP_SYN, 1000, &[]), MS);
            assert_eq!((sent(&a).len(), a.socket_count()), (0, 1), "{from:?} to {to:?}");
            assert!(a.link().loopback.is_empty());
        }
        a.receive_frame(&forged((LAN_B, 5), ours, 1, 0, TCP_SYN, 1000, &[]), MS);
        assert_eq!((sent(&a).len(), a.socket_count()), (1, 2), "a neighbour is answered");
        // A packet from this machine to its own port and back has no other end either.
        a.input(&forged(ours, ours, 1, 0, TCP_SYN, 1000, &[]), FrameOrigin::Loopback);
        assert_eq!(a.socket_count(), 2);
        assert!(a.link().loopback.is_empty());
    }

    #[test]
    fn a_half_open_connection_answers_a_syn_ack_with_an_ack() {
        let (a, _) = stacks();
        listening(&a, 7000, 4);
        let (from, to) = ((LAN_B, 5), (LAN_A, 7000));
        for (flags, answer) in [(TCP_SYN, TCP_SYN | TCP_ACK), (TCP_SYN, TCP_SYN | TCP_ACK), (TCP_SYN | TCP_ACK, TCP_ACK)] {
            a.receive_frame(&forged(from, to, 9, 0, flags, 1000, &[]), MS);
            let out = sent(&a);
            assert_eq!((out.len(), out[0][47]), (1, answer));
        }
    }

    #[test]
    fn one_call_takes_a_bounded_share_of_the_loopback_queue() {
        let (a, _) = stacks();
        let frame = forged((LAN_A, 5), (LAN_A, 6), 0, 0, TCP_RST, 0, &[]);
        a.link().loopback.extend((0..LOOPBACK_BUDGET + 3).map(|_| FrameBuf(frame.clone())));
        a.run_loopback();
        assert_eq!(a.link().loopback.len(), 3);
        a.link().loopback.extend((0..LOOPBACK_BUDGET).map(|_| FrameBuf(frame.clone())));
        assert_eq!(a.poll_timers_ns(MS), 0, "the worker comes back for the rest");
        assert!(a.poll_timers_ns(MS) > 0 && a.link().loopback.is_empty());
    }

    #[test]
    fn a_syn_flood_pushes_out_its_own_and_not_the_listener() {
        let (a, _) = stacks();
        let listener = listening(&a, 8790, 2);
        let to = (LAN_A, 8790);
        for i in 0..HALF_OPEN_MAX as u16 + 40 {
            a.receive_frame(&forged(([10, 0, 2, 100], 1000 + i), to, 1, 0, TCP_SYN, 1000, &[]), MS);
        }
        sent(&a);
        assert_eq!(a.socket_count(), 1 + HALF_OPEN_MAX);
        let peer = (LAN_B, 5);
        a.receive_frame(&forged(peer, to, 1, 0, TCP_SYN, 1000, &[]), MS);
        let answer = sent(&a).pop().unwrap();
        let ack = u32::from_be_bytes(answer[38..42].try_into().unwrap()).wrapping_add(1);
        a.receive_frame(&forged(peer, to, 2, ack, TCP_ACK, 1000, &[]), MS);
        assert!(a.accept(listener, &mut (0, 0)) >= 0);
        // The invented peers are given up after a few answers, in seconds.
        let mut now = MS;
        while a.socket_count() > 2 {
            assert!(now < 15_000 * MS);
            now += a.poll_timers_ns(now).max(1);
        }
        with_tcp(&a, listener, |t| assert!(t.half_open.is_empty()));
    }

    #[test]
    fn receive_memory_follows_delivery_and_has_a_budget() {
        let total = Arc::<AtomicUsize>::default();
        let mut tcp = Tcp::new(&total);
        tcp.state = TcpState::Established;
        tcp.peer_scale = Some(6);
        tcp.receive(RX_CAP as u32 - 1, b"x", false, 0);
        assert_eq!((tcp.rx.len(), tcp.ranges.len()), (0, 0), "one far byte holds no window's worth");
        for i in 0..2 * MAX_RANGES as u32 {
            tcp.receive(2 + 2 * i, b"x", false, 0);
        }
        assert_eq!(tcp.ranges.len(), MAX_RANGES);
        tcp.receive(3, b"x", false, 0);
        assert_eq!(tcp.ranges.len(), MAX_RANGES - 1, "one that joins two ranges is taken");
        // What arrives in order is always taken, and lets more be kept ahead.
        let block = vec![1; 48 << 10];
        for _ in 0..2 { tcp.receive(tcp.rcv_nxt, &block, false, 0); }
        assert_eq!((tcp.ready, total.load(Ordering::Relaxed)), (96 << 10, tcp.rx.len()));
        tcp.receive(tcp.rcv_nxt + (200 << 10), b"x", false, 0);
        assert_eq!(tcp.ranges.len(), 1);
        assert_eq!(tcp.window(), RX_CAP - tcp.ready);
        // Other sockets hold the budget: this one's window shrinks to its floor.
        total.fetch_add(RX_BUDGET, Ordering::Relaxed);
        assert_eq!(tcp.window(), 0);
        assert_eq!(Tcp { peer_scale: Some(6), ..Tcp::new(&total) }.window(), RX_FLOOR);
        drop(tcp);
        assert_eq!(total.load(Ordering::Relaxed), RX_BUDGET, "a socket that goes returns its share");
    }

    /// Runs the timers of `net` alone until it has no socket, for at most `limit` seconds.
    fn seconds_until_empty(net: &NetStack, limit: u64, answer: &mut dyn FnMut(&[u8])) -> u64 {
        let start = net.now();
        while net.socket_count() != 0 {
            net.poll_timers_ns(net.now() + net.poll_timers_ns(net.now()).max(1));
            for frame in sent(net) { answer(&frame); }
            assert!(net.now() - start < limit * 1000 * MS, "a socket stayed");
        }
        (net.now() - start) / (1000 * MS)
    }

    #[test]
    fn a_closed_connection_leaves_a_peer_with_a_shut_window() {
        // The peer went to sleep: no probe is answered.
        let (a, client, b, _, mut wire) = connected();
        fill_window(&a, client, &b, &mut wire, &vec![1; RX_CAP + 1]);
        assert_eq!(a.close(client), 0);
        seconds_until_empty(&a, 40, &mut |_| {});
        assert_eq!(a.timers().heap.len(), 0);

        // It is there, answers every probe, and never reads.
        let (a, client, b, _, mut wire) = connected();
        fill_window(&a, client, &b, &mut wire, &vec![1; RX_CAP + 1]);
        a.close(client);
        let took = seconds_until_empty(&a, 80, &mut |frame| {
            b.receive_frame(frame, b.now());
            for ack in sent(&b) { a.receive_frame(&ack, a.now()); }
        });
        assert!(took >= ORPHAN_ZERO_NS / (1000 * MS));
    }

    #[test]
    fn an_open_connection_outlives_a_shut_window_and_not_its_peer() {
        let (a, client, b, server, mut wire) = connected();
        fill_window(&a, client, &b, &mut wire, &vec![1; RX_CAP + 1]);
        for _ in 0..100 {
            a.poll_timers_ns(a.now() + 4000 * MS);
            for frame in sent(&a) { b.receive_frame(&frame, a.now()); }
            for ack in sent(&b) { a.receive_frame(&ack, a.now()); }
        }
        assert_eq!(a.poll_events(client, 0), 0, "the peer still answers");

        // Idle: questions go out, and answers keep the connection.
        let (a, client, b, server2, _) = connected();
        let _ = server;
        for _ in 0..20 {
            a.poll_timers_ns(a.now() + KEEP_IDLE_NS);
            let probes = sent(&a);
            assert_eq!(probes.len(), 1);
            b.receive_frame(&probes[0], a.now());
            let answers = sent(&b);
            assert_eq!(answers.len(), 1);
            a.receive_frame(&answers[0], a.now());
        }
        assert_eq!((a.poll_events(client, 0), b.poll_events(server2, POLLIN)), (0, 0));
        for _ in 0..=KEEP_PROBES { a.poll_timers_ns(a.now() + KEEP_IDLE_NS); }
        assert_eq!(a.set_opt(client, OPT_TAKE_ERROR, 0), ETIMEDOUT);
    }

    #[test]
    fn a_replaced_address_ends_its_connections_and_keeps_the_listeners() {
        let (a, client, b, server, _) = connected();
        let same = a.config();
        a.forget_neighbours();
        a.reconfigure(same);
        assert_eq!(a.poll_events(client, 0), 0, "the same address keeps them");
        a.reconfigure(NetConfig { local_ip: [10, 0, 2, 77], ..same });
        assert_eq!(a.set_opt(client, OPT_TAKE_ERROR, 0), ECONNABORTED);
        assert_eq!((a.close(client), a.socket_count()), (0, 0));
        b.change_link(NetConfig { local_ip: [0; 4], ..b.config() });
        assert_eq!(b.recv(server, &mut [0], 0, &mut (0, 0)), -ECONNABORTED as isize);
        assert_eq!(b.read_table().listeners.len(), 1);
    }

    #[test]
    fn a_stack_that_panicked_serves_again() {
        let (a, client, b, server, _) = connected();
        let udp = b.open(2, 2, 0) as u32;
        assert_eq!(b.bind(udp, 0, 9), 0);
        std::thread::scope(|s| {
            let broken = s.spawn(|| {
                let _table = b.write_table();
                let _link = b.link();
                let _timers = b.timers();
                std::panic::resume_unwind(Box::new(()));
            });
            assert!(broken.join().is_err());
        });
        b.recover();
        assert_eq!(b.set_opt(server, OPT_TAKE_ERROR, 0), ECONNABORTED);
        assert_eq!(b.close(server), 0);
        a.close(client);
        let again = a.open(2, 1, 0) as u32;
        a.connect(again, addr(LAN_B), 7000);
        let from = a.open(2, 2, 0) as u32;
        a.send(from, b"hi", Some((addr(LAN_B), 9)));
        let mut wire = Wire { now: a.now().max(b.now()) / MS + 1, sent: 0, lost: 0 };
        for _ in 0..3 { wire.round(&a, &b, &mut |_, _| false); }
        assert_ne!(a.poll_events(again, POLLOUT) & POLLOUT, 0, "the listener still listens");
        assert_eq!(b.recv(udp, &mut [0; 4], 0, &mut (0, 0)), 2);
    }

    #[test]
    fn a_path_that_takes_less_gets_shorter_segments() {
        let (a, client, _, _, _) = connected();
        assert_eq!(a.send(client, &[7; MSS], None), MSS as isize);
        let frame = sent(&a).pop().unwrap();
        let report = |quoted: &[u8], mtu: u16| {
            let mut f = FrameBuf(vec![0; 42]);
            f.0.extend_from_slice(&quoted[14..42]);
            f.0[34..36].copy_from_slice(&[3, 4]);
            f.0[40..42].copy_from_slice(&mtu.to_be_bytes());
            let sum = checksum(&[&f.0[34..]]);
            f.0[36..38].copy_from_slice(&sum.to_be_bytes());
            f.ipv4([192, 0, 2, 1], LAN_A, IP_PROTO_ICMP, 1);
            f.0[12] = 8;
            f.0
        };
        let mut blind = frame.clone();
        blind[38] ^= 0x40;
        a.receive_frame(&report(&blind, 1400), a.now());
        assert!(sent(&a).is_empty(), "a sequence number that is not under way");
        a.receive_frame(&report(&frame, 1400), a.now());
        let again = sent(&a);
        assert_eq!(again.iter().map(|f| f.len() - 54).collect::<Vec<_>>(), [1360, 100]);
        assert_eq!(&again[0][38..42], &frame[38..42]);
        a.receive_frame(&report(&frame, 0), a.now());
        assert_eq!(with_tcp(&a, client, |t| t.peer_mss), LEAST_MSS);
    }

    #[test]
    fn free_ports_come_in_no_order_and_idle_buffers_go() {
        let (a, _) = stacks();
        let mut ports: Vec<u16> = (0..64).map(|_| {
            let id = a.open(2, 2, 0) as u32;
            assert_eq!(a.bind(id, 0, 0), 0);
            let mut name = (0, 0);
            a.get_addr(id, 0, &mut name);
            name.1
        }).collect();
        assert!(ports.iter().all(|&p| p >= EPHEMERAL_FIRST));
        assert!(ports.windows(2).filter(|w| w[1] == w[0].wrapping_add(1)).count() < 4);
        ports.sort_unstable();
        ports.dedup();
        assert_eq!(ports.len(), 64);

        let frames: Vec<_> = (0..500).map(|_| a.pool.frame(0)).collect();
        for frame in frames { a.pool.recycle(frame.0); }
        assert_eq!(a.pool.trim(0), Some(1000 * MS));
        let busy: Vec<_> = (0..200).map(|_| a.pool.frame(0)).collect();
        for frame in busy { a.pool.recycle(frame.0); }
        assert_eq!(a.pool.trim(1000 * MS), Some(2000 * MS), "what was used stays another second");
        assert_eq!(a.pool.trim(1500 * MS), Some(2000 * MS));
        assert_eq!(a.pool.trim(2000 * MS), None);
    }

    const WIFI_MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];
    const WIFI_IP: [u8; 4] = [192, 0, 2, 15];
    const WIFI_PEER: [u8; 4] = [192, 0, 2, 2];

    /// A machine on two networks with a neighbour on each: `(machine, on Ethernet, on Wi-Fi)`.
    fn two_links() -> (NetStack, NetStack, NetStack) {
        let (a, b) = stacks();
        a.change_link_on(IfId::Wifi, NetConfig::static_ipv4(WIFI_MAC, WIFI_IP, [0; 6], WIFI_PEER));
        a.set_link_up(IfId::Wifi, true);
        let w = NetStack::new(NetConfig::static_ipv4([2, 0, 0, 0, 0, 2], WIFI_PEER, [0; 6], [0; 4]), [3; 32]);
        (a, b, w)
    }

    /// Carries frames both ways on both links until all is quiet. Returns how many the machine
    /// sent on each.
    fn settle(a: &NetStack, peers: [&NetStack; 2]) -> [usize; 2] {
        let mut counts = [0; 2];
        // Paced segments wait for the clock.
        let now = a.now() + MS;
        a.poll_timers_ns(now);
        loop {
            let mut any = false;
            for (iface, peer) in IfId::ALL.into_iter().zip(peers) {
                let (mut out, mut back) = (Vec::new(), Vec::new());
                a.take_tx_on(iface, &mut out);
                counts[iface as usize] += out.len();
                for frame in &out { peer.receive_frame(frame, now); }
                peer.finish_rx_batch();
                peer.take_tx(&mut back);
                for frame in &back { a.receive_frame_on(iface, frame, now); }
                any |= !out.is_empty() || !back.is_empty();
            }
            a.finish_rx_batch();
            if !any { return counts; }
        }
    }

    fn dial(from: &NetStack, to: [u8; 4], port: u16) -> u32 {
        let id = from.open(2, 1, 0) as u32;
        assert_eq!(from.connect(id, addr(to), port), -EINPROGRESS);
        id
    }

    fn read(net: &NetStack, id: u32) -> Vec<u8> {
        let mut buf = [0; 64];
        let n = net.recv(id, &mut buf, 0, &mut (0, 0));
        buf[..n.max(0) as usize].to_vec()
    }

    #[test]
    fn one_listener_serves_both_links_and_each_connection_keeps_its_own() {
        let (a, b, w) = two_links();
        let listener = listening(&a, 7000, 4);
        let clients = [dial(&b, LAN_A, 7000), dial(&w, WIFI_IP, 7000)];
        settle(&a, [&b, &w]);
        let servers = [0; 2].map(|_| a.accept(listener, &mut (0, 0)) as u32);
        for (i, id) in servers.into_iter().enumerate() {
            let mut own = (0, 0);
            assert_eq!(a.get_addr(id, 0, &mut own), 0);
            assert_eq!(own.0, addr([LAN_A, WIFI_IP][i]));
            assert_eq!(a.send(id, b"hello", None), 5);
            let sent = settle(&a, [&b, &w]);
            assert!(sent[i] > 0 && sent[1 - i] == 0, "{sent:?}");
            assert_eq!(read([&b, &w][i], clients[i]), b"hello");
        }
        // Wi-Fi moves to another network, and Ethernet's connection and neighbours stay.
        let frames = a.link().on(IfId::Ethernet).arp.entries.len();
        assert_eq!(a.send(servers[1], b"late", None), 4);
        a.change_link_on(IfId::Wifi, NetConfig::static_ipv4(WIFI_MAC, [0; 4], [0; 6], [0; 4]));
        assert_eq!(a.set_opt(servers[1], OPT_TAKE_ERROR, 0), ECONNABORTED);
        assert_eq!(a.link().on(IfId::Ethernet).arp.entries.len(), frames);
        assert_eq!(a.send(servers[0], b"still", None), 5);
        assert_eq!(settle(&a, [&b, &w])[1], 0, "frames for the old network are gone");
        assert_eq!(read(&b, clients[0]), b"still");
        // A listener kept to one interface refuses the other's callers.
        let own = a.open(2, 1, 0) as u32;
        assert_eq!((a.set_opt(own, OPT_BIND_IFACE, 0), a.bind(own, 0, 7001), a.listen(own, 1)), (0, 0, 0));
        a.reconfigure_on(IfId::Wifi, NetConfig { local_ip: WIFI_IP, ..a.config_on(IfId::Wifi) });
        let refused = dial(&w, WIFI_IP, 7001);
        settle(&a, [&b, &w]);
        assert_eq!(w.set_opt(refused, OPT_TAKE_ERROR, 0), ECONNREFUSED);
    }

    #[test]
    fn unbound_packets_take_the_only_link_or_the_first_that_is_up() {
        let (a, b, w) = two_links();
        let far = [203, 0, 113, 9];
        let via = |iface: Option<IfId>, bound: [u8; 4], to: [u8; 4]| a.link().path(iface, bound, to);
        let (eth, wifi) = ((Some(IfId::Ethernet), LAN_A), (Some(IfId::Wifi), WIFI_IP));
        assert_eq!([LAN_B, WIFI_PEER, far, [255; 4], [224, 0, 0, 251]].map(|to| via(None, [0; 4], to)), [eth, wifi, eth, eth, eth]);
        assert_eq!((via(None, WIFI_IP, far), via(Some(IfId::Wifi), [0; 4], LAN_B)), (wifi, wifi), "a bound socket keeps to its link");
        assert_eq!([LAN_A, WIFI_IP].map(|own| via(None, [0; 4], own).0), [None; 2]);

        // The cable goes: new packets leave by Wi-Fi, and what is bound to Ethernet stays there.
        a.set_link_up(IfId::Ethernet, false);
        assert_eq!([LAN_B, far].map(|to| via(None, [0; 4], to)), [wifi; 2]);
        assert_eq!((via(None, LAN_A, far), a.default_iface()), (eth, IfId::Wifi));
        a.set_link_up(IfId::Ethernet, true);
        assert_eq!(a.default_iface(), IfId::Ethernet);
        // A link without an address waits for its lease, both on one network are no choice.
        a.reconfigure(NetConfig { local_ip: [0; 4], ..a.config() });
        assert_eq!(via(None, [0; 4], far), wifi);
        a.reconfigure(NetConfig { local_ip: [192, 0, 2, 14], ..a.config() });
        assert_eq!(via(None, [0; 4], WIFI_PEER), (Some(IfId::Ethernet), [192, 0, 2, 14]));

        // A connection made on Wi-Fi by its address reaches a listener there.
        let listener = listening(&w, 80, 1);
        let id = a.open(2, 1, 0) as u32;
        assert_eq!((a.bind(id, addr(WIFI_IP), 0), a.connect(id, addr(WIFI_PEER), 80)), (0, -EINPROGRESS));
        assert_eq!(settle(&a, [&b, &w])[0], 0);
        assert!(w.accept(listener, &mut (0, 0)) >= 0);
    }

    #[test]
    fn each_link_has_its_own_datagrams_echoes_and_arp_answers() {
        let (a, b, w) = two_links();
        let ids = IfId::ALL.map(|iface| {
            let id = a.open(2, 2, 0) as u32;
            assert_eq!((a.set_opt(id, OPT_BIND_IFACE, iface as i64), a.bind(id, 0, 68)), (0, 0));
            assert_eq!(a.set_opt(id, OPT_BIND_IFACE, 0), -EINVAL, "too late");
            id
        });
        let third = a.open(2, 2, 0) as u32;
        assert_eq!((a.set_opt(third, OPT_BIND_IFACE, 2), a.bind(third, 0, 68)), (-EINVAL, -EADDRINUSE));
        for (i, peer) in [&b, &w].into_iter().enumerate() {
            // The answer of a DHCP server comes to everyone on its link.
            let server = peer.open(2, 2, 0) as u32;
            assert_eq!(peer.send(server, b"lease", Some((addr([255; 4]), 68))), 5);
            settle(&a, [&b, &w]);
            assert_eq!((read(&a, ids[i]), read(&a, ids[1 - i])), (b"lease".to_vec(), Vec::new()));
            assert_eq!(a.send(ids[i], b"ask", Some((addr([255; 4]), 67))), 3);
            let sent = settle(&a, [&b, &w]);
            assert_eq!((sent[i], sent[1 - i]), (1, 0));
        }
        // One link does not answer for the other's address.
        w.link().on_mut(IfId::Ethernet).emit_arp(&w.pool, 1, [0; 6], LAN_A);
        w.link().on_mut(IfId::Ethernet).emit_arp(&w.pool, 1, [0; 6], WIFI_IP);
        for frame in sent(&w) { a.receive_frame_on(IfId::Wifi, &frame, MS); }
        let mut out = Vec::new();
        a.take_tx_on(IfId::Wifi, &mut out);
        assert_eq!((out.len(), &out[0][6..12], sent(&a).len()), (1, &WIFI_MAC[..], 0));
        // An echo request in the frame of a datagram.
        let echo = |to: [u8; 4], from: [u8; 4]| {
            let mut frame = FrameBuf(vec![0; 34]);
            frame.0[12] = 8;
            frame.0.extend([8, 0, 0, 0, 1, 2, 3, 4, 5]);
            let sum = checksum(&[&frame.0[34..]]);
            frame.0[36..38].copy_from_slice(&sum.to_be_bytes());
            frame.ipv4(from, to, IP_PROTO_ICMP, 1);
            frame.0
        };
        a.receive_frame_on(IfId::Wifi, &echo(WIFI_IP, WIFI_PEER), MS);
        a.receive_frame_on(IfId::Wifi, &echo(LAN_A, WIFI_PEER), MS);
        out.clear();
        a.take_tx_on(IfId::Wifi, &mut out);
        assert_eq!(out.len(), 1, "only its own address answers");
        assert_eq!((&out[0][26..34], &out[0][34..36], &out[0][38..]), (&[WIFI_IP, WIFI_PEER].concat()[..], &[0, 0][..], &[1, 2, 3, 4, 5][..]));
        assert_eq!(checksum(&[&out[0][34..]]), 0);
    }
}
